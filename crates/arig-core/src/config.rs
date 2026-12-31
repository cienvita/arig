use crate::event::Bus;
use crate::refs::{self, Address};
use crate::registry::Registry;
use crate::runtime::docker;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Top-level arig config. Lives at `arig.yaml` by default.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
pub struct ArigConfig {
    /// The format this file is written in. Left out, it is 1. It goes up only
    /// when a change would alter what an existing config means; an arig that
    /// reads a higher number than it knows refuses the file.
    #[serde(default = "default_version")]
    #[schemars(range(min = 1))]
    pub version: u32,
    /// Directories arig writes to. Defaults under `.arig/var/`.
    #[serde(default)]
    pub dirs: DirsConfig,
    /// Services to supervise, keyed by service name.
    pub services: HashMap<String, ServiceConfig>,
    /// What loading found that still works but should be changed. For
    /// whatever loaded the config to show; nothing in here prints.
    #[serde(skip)]
    pub warnings: Vec<String>,
    /// Where each service that declares an address is reached, worked out
    /// once when the config is loaded.
    #[serde(skip)]
    pub(crate) addresses: HashMap<String, Address>,
}

/// The newest config format this arig reads.
pub const VERSION: u32 = 1;

fn default_version() -> u32 {
    VERSION
}

/// Filesystem locations arig manages.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct DirsConfig {
    /// Base directory for per-session log folders.
    #[serde(default = "default_logs_dir")]
    pub logs: PathBuf,
    /// Scratch directory for temporary files.
    #[serde(default = "default_tmp_dir")]
    #[allow(dead_code)]
    pub tmp: PathBuf,
}

impl Default for DirsConfig {
    fn default() -> Self {
        Self {
            logs: default_logs_dir(),
            tmp: default_tmp_dir(),
        }
    }
}

fn default_logs_dir() -> PathBuf {
    PathBuf::from(".arig/var/logs")
}

fn default_tmp_dir() -> PathBuf {
    PathBuf::from(".arig/var/tmp")
}

/// How arig should treat a service for shutdown and exit semantics.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ServiceType {
    /// Long-running process; arig keeps it alive and stops it on shutdown.
    #[default]
    Service,
    /// Runs to completion once; arig waits for exit before dependents start.
    Oneshot,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ServiceConfig {
    /// Which runtime runs this service. Left out, it is the runtime whose
    /// block the service has (`docker:` for one), or `process`, which runs
    /// `command` via the system shell.
    #[serde(default)]
    pub runtime: String,
    /// Command line to execute. Required by the `process` runtime. On
    /// `docker` it overrides the image's command, and may be omitted.
    pub command: Option<String>,
    /// Command that rebuilds this service; run by `arig build` and
    /// `arig restart --build`. Runs on the host through the system shell, in
    /// working_dir with env, whatever the runtime.
    pub build: Option<String>,
    #[serde(rename = "type", default)]
    pub service_type: ServiceType,
    /// Working directory for the command. Relative to the config file's directory.
    pub working_dir: Option<String>,
    /// Extra environment variables to set for the process. A value may refer
    /// to where another service is reached with `${name.host}` and
    /// `${name.port}`.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Other service names that must be ready before this one starts.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Optional readiness probe. Dependents wait until this passes.
    pub ready: Option<ReadyProbe>,
    /// Maximum time a oneshot may run before it's killed and the wave fails,
    /// and the same limit for this service's `build`. A long-running service's
    /// own process is not bound by it. e.g. "5m", "30s". No default: opt-in.
    #[serde(default, with = "humantime_serde")]
    #[schemars(with = "Option<String>")]
    pub timeout: Option<Duration>,
    /// Optional shutdown hook. When present, this command is run instead of
    /// signalling the process directly. Useful for thin CLI wrappers that
    /// delegate to a daemon (e.g. `docker compose up`).
    pub shutdown: Option<ShutdownConfig>,
    /// What to do when a long-running service exits by itself once the
    /// stack is up. `never`, the default, takes the rest of the stack down;
    /// `on-failure` starts it again after a non-zero exit, `always` after
    /// any exit.
    #[serde(default)]
    pub restart: RestartPolicy,
    /// Where this service is reached from the host, as "host:port": what
    /// `${name.host}` and `${name.port}` stand for. Left out, it is taken
    /// from the readiness probe, then from the runtime (a docker service's
    /// first published port).
    pub address: Option<String>,
    /// Every other key. A key named after a runtime is that runtime's block,
    /// which it reads and checks itself.
    #[serde(flatten)]
    pub blocks: BTreeMap<String, serde_json::Value>,
}

impl ServiceConfig {
    /// A runtime's block, read as the type the runtime expects. `None` when
    /// the service has no such block.
    pub fn block<T: DeserializeOwned>(&self, name: &str) -> anyhow::Result<Option<T>> {
        let Some(value) = self.blocks.get(name) else {
            return Ok(None);
        };
        serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|err| anyhow::anyhow!("`{name}:` block: {err}"))
    }
}

/// What an exit nobody asked for leads to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    /// The exit is a failure of the stack, which is shut down.
    #[default]
    Never,
    /// Start the service again if it exited with a non-zero status.
    OnFailure,
    /// Start the service again whatever it exited with.
    Always,
}

impl RestartPolicy {
    /// Whether an exit is one this policy starts the service again after.
    /// `clean` is whether it exited with status zero.
    pub fn covers(self, clean: bool) -> bool {
        match self {
            RestartPolicy::Never => false,
            RestartPolicy::OnFailure => !clean,
            RestartPolicy::Always => true,
        }
    }
}

/// Shutdown hook configuration for a service.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ShutdownConfig {
    /// Command to run to stop the service.
    pub command: String,
    /// How long to wait for the main process to exit after the command runs.
    /// Falls back to signal/kill if the process is still alive. e.g. "30s", "2m".
    #[serde(default = "default_shutdown_timeout", with = "humantime_serde")]
    #[schemars(with = "String")]
    pub timeout: Duration,
}

fn default_shutdown_timeout() -> Duration {
    Duration::from_secs(30)
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ReadyProbe {
    /// TCP host:port to connect to. Probe passes when connect() succeeds.
    pub tcp: Option<String>,
    /// URL to GET, e.g. "http://127.0.0.1:8080/healthz". Probe passes on a
    /// status from 200 to 399. Plain http only.
    pub http: Option<String>,
    /// Command to run. Probe passes when it exits 0. Runs on the host through
    /// the system shell, in the service's working_dir with its env, whatever
    /// the runtime. A run still going after 10s is killed and tried again.
    pub command: Option<String>,
    /// Total time to keep retrying before giving up. e.g. "30s", "1m 30s".
    #[serde(default = "default_probe_timeout", with = "humantime_serde")]
    #[schemars(with = "String")]
    pub timeout: Duration,
}

fn default_probe_timeout() -> Duration {
    Duration::from_secs(60)
}

impl ArigConfig {
    /// A config of these services and nothing else, for tests that build one
    /// without a file.
    #[cfg(test)]
    pub(crate) fn of(services: HashMap<String, ServiceConfig>) -> Self {
        Self {
            version: VERSION,
            dirs: DirsConfig::default(),
            services,
            warnings: Vec::new(),
            addresses: HashMap::new(),
        }
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let contents = std::fs::read_to_string(path)?;
        Self::parse(&contents, path.parent().unwrap_or(Path::new("")))
    }

    /// Read a config from its text. `base` is the directory of the file it
    /// came from, which a relative `working_dir` is taken from.
    pub(crate) fn parse(contents: &str, base: &Path) -> anyhow::Result<Self> {
        let mut config: ArigConfig = serde_yaml::from_str(contents)?;
        if config.version == 0 || config.version > VERSION {
            anyhow::bail!(
                "this config is version {}, and this arig reads up to version {VERSION}; run `arig update`",
                config.version
            );
        }
        config.rebase_working_dirs(base);
        // Only what a runtime says about a block is asked for here. Nothing
        // is spawned, so nothing is emitted and the bus has no listener.
        config.resolve(&Registry::with_builtins(&Bus::new(1)))?;
        Ok(config)
    }

    /// Settle what the text leaves open: which runtime each service runs on,
    /// and where each is reached, which the references in `env:` then use.
    fn resolve(&mut self, registry: &Registry) -> anyhow::Result<()> {
        let mut names: Vec<String> = self.services.keys().cloned().collect();
        names.sort_unstable();

        for name in &names {
            let service = self.services.get_mut(name).expect("a key of the map");
            if let Some(warning) = move_old_docker_keys(name, service)? {
                self.warnings.push(warning);
            }
            pick_runtime(name, service, registry)?;

            let declared = match &service.address {
                Some(address) => Some(refs::split_host_port(address).ok_or_else(|| {
                    anyhow::anyhow!("service '{name}': address '{address}' is not host:port")
                })?),
                None => None,
            };
            let address = declared.or_else(|| refs::probed(service)).or_else(|| {
                registry
                    .runtime(&service.runtime)
                    .ok()
                    .and_then(|runtime| runtime.address(service))
            });
            if let Some(address) = address {
                self.addresses.insert(name.clone(), address);
            }
        }

        refs::resolve_env(self)
    }

    /// Where a service is reached from the host: what `${name.host}` and
    /// `${name.port}` stand for. It is the service's `address:`, or else the
    /// target of its readiness probe, or else what its runtime reports.
    /// `None` for a service that is not in the config or declares no address.
    pub fn address(&self, service: &str) -> Option<Address> {
        self.addresses.get(service).cloned()
    }

    /// The JSON schema of the config file, with the block of every runtime
    /// that has one.
    pub fn schema() -> schemars::Schema {
        let mut schema = schemars::schema_for!(ArigConfig);
        let registry = Registry::with_builtins(&Bus::new(1));
        let properties = schema
            .get_mut("$defs")
            .and_then(|defs| defs.get_mut("ServiceConfig"))
            .and_then(|service| service.get_mut("properties"))
            .and_then(|properties| properties.as_object_mut())
            .expect("a service has properties");
        for (name, block) in registry.block_schemas() {
            properties.insert(name.to_string(), block.to_value());
        }
        // The empty string a missing `runtime:` is read as is not something
        // to write: loading replaces it.
        if let Some(runtime) = properties
            .get_mut("runtime")
            .and_then(|r| r.as_object_mut())
        {
            runtime.remove("default");
        }
        schema
    }

    /// Take what is still relative from `workspace`, and run every service
    /// that does not say where to in it. What is left relative would otherwise
    /// depend on the current directory, which is the process's and not ours.
    pub(crate) fn root_at(&mut self, workspace: &Path) {
        self.dirs.logs = workspace.join(&self.dirs.logs);
        self.dirs.tmp = workspace.join(&self.dirs.tmp);
        for service in self.services.values_mut() {
            let dir = match &service.working_dir {
                Some(dir) => workspace.join(dir).components().collect(),
                None => workspace.to_path_buf(),
            };
            service.working_dir = Some(dir.to_string_lossy().into_owned());
        }
    }

    /// `working_dir` is documented as relative to the config file's directory,
    /// which is not necessarily where the supervisor runs: `--file` can name a
    /// config in another directory. Rebase once here so every consumer, the
    /// spawn path and the shutdown hook alike, sees a resolved value.
    fn rebase_working_dirs(&mut self, base: &Path) {
        // An empty base means the config sits in the working directory, so a
        // relative working_dir already resolves correctly.
        if base.as_os_str().is_empty() {
            return;
        }
        for service in self.services.values_mut() {
            let Some(dir) = &service.working_dir else {
                continue;
            };
            let dir = Path::new(dir);
            if dir.is_relative() {
                // Collecting the components drops the interior `.` a joined
                // `./inner` would otherwise leave in the middle of the path,
                // which only shows up as noise in logs and errors. `..` is
                // left alone; resolving it here would be wrong across symlinks.
                let joined: PathBuf = base.join(dir).components().collect();
                service.working_dir = Some(joined.to_string_lossy().into_owned());
            }
        }
    }
}

/// `image` and `ports` used to sit beside the keys every service has. Until
/// they stop being read there, put them where they belong now and say what
/// to write instead.
fn move_old_docker_keys(name: &str, service: &mut ServiceConfig) -> anyhow::Result<Option<String>> {
    let image = service.blocks.remove("image");
    let ports = service.blocks.remove("ports");
    if image.is_none() && ports.is_none() {
        return Ok(None);
    }

    if service.runtime != docker::NAME {
        // Not a docker service: `image` was never read, and `ports` only
        // gave the service an address when its probe had none to give.
        let first = ports
            .as_ref()
            .and_then(|ports| ports.get(0))
            .and_then(|port| {
                port.as_str()
                    .map(str::to_string)
                    .or(port.as_u64().map(|n| n.to_string()))
            })
            .and_then(|port| docker::published(&port));
        return Ok(Some(match first {
            Some(address) if service.address.is_none() && refs::probed(service).is_none() => {
                let warning = format!(
                    "service '{name}': `ports` is for docker services, and will stop being read here in a later release. For the address it gave this service, write `address: {address}`"
                );
                service.address = Some(address.to_string());
                warning
            }
            _ => format!(
                "service '{name}': `image` and `ports` are for docker services and are ignored here"
            ),
        }));
    }

    if service.blocks.contains_key(docker::NAME) {
        anyhow::bail!(
            "service '{name}' has `image` or `ports` beside its `docker:` block; keep them in the block"
        );
    }
    let mut block = serde_json::Map::new();
    if let Some(image) = image {
        block.insert("image".to_string(), image);
    }
    if let Some(ports) = ports {
        block.insert("ports".to_string(), ports);
    }
    let block = serde_json::Value::Object(block);
    let example = serde_yaml::to_string(&BTreeMap::from([(
        name,
        BTreeMap::from([(docker::NAME, &block)]),
    )]))
    .unwrap_or_default();
    service.blocks.insert(docker::NAME.to_string(), block);
    Ok(Some(format!(
        "service '{name}': `image` and `ports` have moved into a `docker:` block, and will stop being read beside it in a later release. `runtime: docker` is not needed with the block. Write:\n{}",
        indent(example.trim_end())
    )))
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|line| format!("    {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The runtime a service runs on: the one it names, or the one whose block
/// it has, or `process`.
fn pick_runtime(
    name: &str,
    service: &mut ServiceConfig,
    registry: &Registry,
) -> anyhow::Result<()> {
    let blocks: Vec<&str> = registry
        .runtime_names()
        .into_iter()
        .filter(|runtime| service.blocks.contains_key(*runtime))
        .collect();
    if blocks.len() > 1 {
        anyhow::bail!(
            "service '{name}' has blocks for more than one runtime ({}); keep one",
            blocks.join(", ")
        );
    }
    match blocks.first() {
        Some(block) if service.runtime.is_empty() => service.runtime = block.to_string(),
        Some(block) if service.runtime != *block => anyhow::bail!(
            "service '{name}' names the runtime '{}' but has a `{block}:` block",
            service.runtime
        ),
        Some(_) => {}
        None if service.runtime.is_empty() => {
            service.runtime = crate::registry::DEFAULT_RUNTIME.to_string()
        }
        None => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(yaml: &str) -> ArigConfig {
        ArigConfig::parse(yaml, Path::new("")).expect("the test config loads")
    }

    fn refused(yaml: &str) -> String {
        match ArigConfig::parse(yaml, Path::new("")) {
            Ok(_) => panic!("the config must be refused"),
            Err(err) => err.to_string(),
        }
    }

    #[test]
    fn a_service_that_names_no_runtime_gets_the_process_one() {
        let config = parse("services:\n  a:\n    command: echo hi\n");

        assert_eq!(config.services["a"].runtime, "process");
        assert_eq!(config.services["a"].command.as_deref(), Some("echo hi"));
        assert!(config.warnings.is_empty(), "got: {:?}", config.warnings);
    }

    #[test]
    fn a_docker_block_selects_the_docker_runtime() {
        let config = parse(
            "services:\n  db:\n    docker:\n      image: postgres:16\n      ports: [\"5432:5432\"]\n",
        );

        let db = &config.services["db"];
        assert_eq!(db.runtime, "docker");
        assert!(db.command.is_none());
        let block: docker::DockerConfig = db.block("docker").expect("read").expect("present");
        assert_eq!(block.image, "postgres:16");
        assert_eq!(block.ports, ["5432:5432"]);
        assert!(config.warnings.is_empty(), "got: {:?}", config.warnings);
    }

    #[test]
    fn a_runtime_named_beside_its_own_block_is_accepted() {
        let config = parse("services:\n  db:\n    runtime: docker\n    docker:\n      image: pg\n");
        assert_eq!(config.services["db"].runtime, "docker");
    }

    #[test]
    fn a_runtime_that_is_not_the_one_the_block_belongs_to_is_refused() {
        let err = refused("services:\n  db:\n    runtime: process\n    docker:\n      image: pg\n");
        assert!(err.contains("names the runtime 'process'"), "got: {err}");
        assert!(err.contains("`docker:` block"), "got: {err}");
    }

    #[test]
    fn image_and_ports_beside_the_common_keys_still_work_and_say_what_to_write() {
        let config = parse(
            "services:\n  db:\n    runtime: docker\n    image: postgres:16\n    ports: [\"5432:5432\"]\n",
        );

        let db = &config.services["db"];
        let block: docker::DockerConfig = db.block("docker").expect("read").expect("present");
        assert_eq!(block.image, "postgres:16");
        assert_eq!(block.ports, ["5432:5432"]);
        assert!(!db.blocks.contains_key("image") && !db.blocks.contains_key("ports"));

        let [warning] = config.warnings.as_slice() else {
            panic!("one warning, got: {:?}", config.warnings);
        };
        assert!(warning.contains("service 'db'"), "got: {warning}");
        assert!(
            warning.contains("    db:\n      docker:\n        image: postgres:16\n"),
            "got: {warning}"
        );
    }

    #[test]
    fn image_both_beside_and_inside_the_block_is_refused() {
        let err = refused(
            "services:\n  db:\n    runtime: docker\n    image: pg\n    docker:\n      image: pg\n",
        );
        assert!(err.contains("beside its `docker:` block"), "got: {err}");
    }

    #[test]
    fn ports_on_a_service_that_is_not_a_container_still_gives_it_an_address() {
        let config = parse("services:\n  db:\n    command: db\n    ports: [\"15432:5432\"]\n");

        assert_eq!(config.services["db"].runtime, "process");
        assert_eq!(
            config.address("db").expect("an address").to_string(),
            "127.0.0.1:15432"
        );
        let [warning] = config.warnings.as_slice() else {
            panic!("one warning, got: {:?}", config.warnings);
        };
        assert!(
            warning.contains("address: 127.0.0.1:15432"),
            "got: {warning}"
        );
    }

    #[test]
    fn a_probe_still_wins_over_ports_on_a_service_that_is_not_a_container() {
        let config = parse(
            "services:\n  db:\n    command: db\n    ports: [\"15432\"]\n    ready:\n      tcp: 10.0.0.5:6543\n",
        );
        assert_eq!(
            config.address("db").expect("an address").to_string(),
            "10.0.0.5:6543"
        );
        assert_eq!(config.warnings.len(), 1, "got: {:?}", config.warnings);
    }

    #[test]
    fn an_address_wins_over_the_probe_and_the_runtime() {
        let config = parse(
            "services:\n  db:\n    address: db.internal:6000\n    docker:\n      image: pg\n      ports: [\"5432:5432\"]\n    ready:\n      tcp: 10.0.0.5:6543\n",
        );
        assert_eq!(
            config.address("db").expect("an address").to_string(),
            "db.internal:6000"
        );
    }

    #[test]
    fn an_address_that_is_not_host_and_port_is_refused() {
        let err = refused("services:\n  db:\n    command: db\n    address: localhost\n");
        assert!(err.contains("service 'db'"), "got: {err}");
        assert!(err.contains("is not host:port"), "got: {err}");
    }

    #[test]
    fn a_config_that_names_no_version_is_version_one() {
        let config = parse("services:\n  a:\n    command: a\n");
        assert_eq!(config.version, 1);
        assert_eq!(parse("version: 1\nservices: {}\n").version, 1);
    }

    #[test]
    fn a_version_this_arig_does_not_know_is_refused_with_what_to_do() {
        let err = refused("version: 2\nservices: {}\n");
        assert!(err.contains("version 2"), "got: {err}");
        assert!(err.contains("arig update"), "got: {err}");

        assert!(refused("version: 0\nservices: {}\n").contains("version 0"));
    }

    #[test]
    fn the_schema_has_the_block_of_a_runtime_that_has_one() {
        let schema = ArigConfig::schema().to_value();
        let docker = &schema["$defs"]["ServiceConfig"]["properties"]["docker"];
        assert_eq!(docker["required"], serde_json::json!(["image"]));
        assert_eq!(docker["additionalProperties"], serde_json::json!(false));
    }

    #[test]
    fn working_dir_resolves_against_the_config_directory() {
        // Regression: `--file` naming a config elsewhere used to leave
        // working_dir resolving against the invocation directory instead.
        let dir = std::env::temp_dir().join(format!("arig-test-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create dir");
        let path = dir.join("arig.yaml");
        std::fs::write(
            &path,
            "services:\n  a:\n    command: pwd\n    working_dir: ./inner\n",
        )
        .expect("write config");

        let config = ArigConfig::load(&path).expect("load");

        assert_eq!(
            config.services["a"].working_dir.as_deref(),
            Some(dir.join("inner").to_string_lossy().as_ref()),
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_service_that_names_no_directory_runs_in_the_workspace() {
        let workspace = std::env::temp_dir();
        let mut config: ArigConfig = serde_yaml::from_str(
            "services:\n  a:\n    command: pwd\n  b:\n    command: pwd\n    working_dir: ./inner\n",
        )
        .expect("parse");

        config.root_at(&workspace);

        let dir = |name: &str| PathBuf::from(config.services[name].working_dir.clone().unwrap());
        assert_eq!(dir("a"), workspace);
        assert_eq!(dir("b"), workspace.join("inner"));
        assert_eq!(config.dirs.logs, workspace.join(".arig/var/logs"));
    }

    #[test]
    fn an_absolute_working_dir_is_left_alone() {
        let absolute = std::env::temp_dir().join("elsewhere");
        let mut config: ArigConfig = serde_yaml::from_str(&format!(
            "services:\n  a:\n    command: pwd\n    working_dir: {}\n",
            absolute.display()
        ))
        .expect("parse");

        config.rebase_working_dirs(Path::new("/some/config/dir"));

        assert_eq!(
            config.services["a"].working_dir.as_deref(),
            Some(absolute.to_string_lossy().as_ref()),
        );
    }

    #[test]
    fn a_config_in_the_working_directory_leaves_working_dir_alone() {
        let mut config: ArigConfig =
            serde_yaml::from_str("services:\n  a:\n    command: pwd\n    working_dir: ./inner\n")
                .expect("parse");

        config.rebase_working_dirs(Path::new(""));

        assert_eq!(config.services["a"].working_dir.as_deref(), Some("./inner"));
    }
}
