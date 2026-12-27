//! Named implementations of the extension traits. Built-ins register here at
//! startup the same way anything added later will.

use crate::config::ReadyProbe;
use crate::event::Bus;
use crate::probe::command::CommandProbe;
use crate::probe::http::HttpProbe;
use crate::probe::tcp::TcpProbe;
use crate::probe::{HostContext, Probe, ReadyCheck};
use crate::runtime::Runtime;
use crate::runtime::docker::DockerRuntime;
use crate::runtime::process::ProcessRuntime;
use crate::sink::LogSink;
use crate::sink::console::ConsoleSink;
use crate::sink::file::FileSink;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// The runtime a service runs on when its block does not name one.
pub const DEFAULT_RUNTIME: &str = crate::runtime::process::NAME;

/// A readiness check bound to a service, with the kind of probe that produced
/// it so the kernel can name it while it waits.
pub struct BoundProbe {
    pub kind: &'static str,
    pub check: Box<dyn ReadyCheck>,
}

#[derive(Default)]
pub struct Registry {
    runtimes: HashMap<&'static str, Arc<dyn Runtime>>,
    probes: HashMap<&'static str, Arc<dyn Probe>>,
    /// Not keyed by name: nothing selects a sink, they all see everything.
    sinks: Vec<Box<dyn LogSink>>,
}

impl Registry {
    pub fn with_builtins(bus: &Bus, session_dir: &Path) -> Self {
        let mut registry = Self::default();
        registry.register(Arc::new(ProcessRuntime::new(bus.clone())));
        registry.register(Arc::new(DockerRuntime::new(bus.clone())));
        registry.register_probe(Arc::new(TcpProbe));
        registry.register_probe(Arc::new(HttpProbe));
        registry.register_probe(Arc::new(CommandProbe));
        registry.register_sink(Box::new(ConsoleSink));
        registry.register_sink(Box::new(FileSink::new(
            session_dir.to_path_buf(),
            bus.clone(),
        )));
        registry
    }

    pub fn register(&mut self, runtime: Arc<dyn Runtime>) {
        self.runtimes.insert(runtime.name(), runtime);
    }

    pub fn register_probe(&mut self, probe: Arc<dyn Probe>) {
        self.probes.insert(probe.name(), probe);
    }

    pub fn register_sink(&mut self, sink: Box<dyn LogSink>) {
        self.sinks.push(sink);
    }

    /// Hand the sinks to the task that will drive them. They are stateful and
    /// owned by that task, so the registry keeps them only until it starts.
    pub fn take_sinks(&mut self) -> Vec<Box<dyn LogSink>> {
        std::mem::take(&mut self.sinks)
    }

    pub fn runtime(&self, name: &str) -> anyhow::Result<&Arc<dyn Runtime>> {
        self.runtimes
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("unknown runtime '{name}'"))
    }

    /// Resolve the check a `ready:` block asks for. A block that names no
    /// probe is not an error: the service counts as ready once it has started.
    pub fn ready_check(
        &self,
        spec: &ReadyProbe,
        context: &HostContext,
    ) -> anyhow::Result<Option<BoundProbe>> {
        let mut claimed: Vec<&Arc<dyn Probe>> =
            self.probes.values().filter(|p| p.claims(spec)).collect();

        if claimed.len() > 1 {
            let mut names: Vec<&str> = claimed.iter().map(|p| p.name()).collect();
            names.sort_unstable();
            anyhow::bail!(
                "ready block asks for more than one probe ({}); pick one",
                names.join(", ")
            );
        }

        let Some(probe) = claimed.pop() else {
            return Ok(None);
        };
        Ok(Some(BoundProbe {
            kind: probe.name(),
            check: probe.prepare(spec, context)?,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sinks are never driven here, so the directory is never touched.
    fn builtins() -> Registry {
        Registry::with_builtins(&Bus::new(1), Path::new("."))
    }

    #[test]
    fn builtins_include_the_process_runtime() {
        let registry = builtins();
        assert!(registry.runtime(DEFAULT_RUNTIME).is_ok());
    }

    #[test]
    fn an_unregistered_runtime_names_itself_in_the_error() {
        let err = Registry::default()
            .runtime("docker")
            .err()
            .expect("an unregistered name must not resolve");
        assert!(err.to_string().contains("docker"), "got: {err}");
    }

    /// Claims every block, so it collides with the tcp probe.
    struct GreedyProbe;

    impl Probe for GreedyProbe {
        fn name(&self) -> &'static str {
            "greedy"
        }

        fn claims(&self, _spec: &ReadyProbe) -> bool {
            true
        }

        fn prepare(
            &self,
            _spec: &ReadyProbe,
            _context: &HostContext,
        ) -> anyhow::Result<Box<dyn ReadyCheck>> {
            unreachable!("an ambiguous block is rejected before anything is prepared")
        }
    }

    fn spec(tcp: Option<&str>) -> ReadyProbe {
        ReadyProbe {
            tcp: tcp.map(|s| s.to_string()),
            http: None,
            command: None,
            timeout: std::time::Duration::from_secs(60),
        }
    }

    #[test]
    fn a_tcp_block_resolves_to_the_tcp_probe() {
        let bound = builtins()
            .ready_check(&spec(Some("127.0.0.1:5432")), &HostContext::default())
            .expect("resolve")
            .expect("a tcp address selects a probe");

        assert_eq!(bound.kind, crate::probe::tcp::NAME);
        assert_eq!(bound.check.target(), "127.0.0.1:5432");
    }

    #[test]
    fn an_http_block_resolves_to_the_http_probe() {
        let block = ReadyProbe {
            http: Some("http://127.0.0.1:8080/healthz".to_string()),
            ..spec(None)
        };
        let bound = builtins()
            .ready_check(&block, &HostContext::default())
            .expect("resolve")
            .expect("an http url selects a probe");

        assert_eq!(bound.kind, crate::probe::http::NAME);
        assert_eq!(bound.check.target(), "http://127.0.0.1:8080/healthz");
    }

    #[test]
    fn a_command_block_resolves_to_the_command_probe() {
        let block = ReadyProbe {
            command: Some("pg_isready".to_string()),
            ..spec(None)
        };
        let bound = builtins()
            .ready_check(&block, &HostContext::default())
            .expect("resolve")
            .expect("a command selects a probe");

        assert_eq!(bound.kind, crate::probe::command::NAME);
        assert_eq!(bound.check.target(), "pg_isready");
    }

    #[test]
    fn a_block_with_both_a_tcp_address_and_an_http_url_is_rejected() {
        let block = ReadyProbe {
            http: Some("http://127.0.0.1:8080/".to_string()),
            ..spec(Some("127.0.0.1:8080"))
        };
        let err = builtins()
            .ready_check(&block, &HostContext::default())
            .err()
            .expect("a block must pick one probe");
        assert!(err.to_string().contains("http, tcp"), "got: {err}");
    }

    #[test]
    fn a_block_that_names_no_probe_resolves_to_nothing() {
        let bound = builtins()
            .ready_check(&spec(None), &HostContext::default())
            .expect("an empty ready block is allowed");

        assert!(bound.is_none());
    }

    #[test]
    fn a_block_two_probes_claim_is_rejected() {
        let mut registry = builtins();
        registry.register_probe(Arc::new(GreedyProbe));

        let err = registry
            .ready_check(&spec(Some("127.0.0.1:5432")), &HostContext::default())
            .err()
            .expect("an ambiguous block must not resolve");
        assert!(err.to_string().contains("greedy, tcp"), "got: {err}");
    }
}
