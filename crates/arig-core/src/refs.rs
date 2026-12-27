//! References between services in `env:` values: `${db.host}` and
//! `${db.port}` are replaced with where the service `db` can be reached.
//!
//! Nothing here is discovered at run time. An address is whatever the
//! service's own block already says, so a reference resolves when the config
//! is loaded and a bad one fails before anything starts.

use crate::config::{ArigConfig, ServiceConfig};
use std::collections::HashMap;

/// Where a service can be reached from the host arig runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    /// An IPv6 literal keeps its brackets.
    pub host: String,
    pub port: u16,
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.host, self.port)
    }
}

/// The host a published container port is reached on.
const LOCALHOST: &str = "127.0.0.1";

/// Replace every reference in every service's `env:` values.
pub fn resolve_env(config: &mut ArigConfig) -> anyhow::Result<()> {
    let addresses: HashMap<String, Option<Address>> = config
        .services
        .iter()
        .map(|(name, service)| (name.clone(), address(service)))
        .collect();

    for (name, service) in config.services.iter_mut() {
        for (key, value) in service.env.iter_mut() {
            *value = resolve(value, &addresses)
                .map_err(|reason| anyhow::anyhow!("service '{name}': env {key}: {reason}"))?;
        }
    }
    Ok(())
}

/// The address a service declares, from the first of these it has: the
/// target of its readiness probe, which is by definition where it answers,
/// then the host side of its first published port.
pub fn address(service: &ServiceConfig) -> Option<Address> {
    let ready = service.ready.as_ref();
    ready
        .and_then(|ready| ready.tcp.as_deref())
        .and_then(split_host_port)
        .or_else(|| {
            ready
                .and_then(|ready| ready.http.as_deref())
                .and_then(http_address)
        })
        .or_else(|| service.ports.first().and_then(|port| published(port)))
}

/// `host:port`, where the host may be a bracketed IPv6 literal.
fn split_host_port(addr: &str) -> Option<Address> {
    let (host, port) = addr.rsplit_once(':')?;
    if host.is_empty() {
        return None;
    }
    Some(Address {
        host: host.to_string(),
        port: port.parse().ok()?,
    })
}

/// The authority of an `http://` url, with port 80 when it names none.
fn http_address(url: &str) -> Option<Address> {
    let rest = url.strip_prefix("http://")?;
    let authority = rest.split(['/', '?']).next()?;
    // What follows the last ']' is the port of a bracketed IPv6 literal, or
    // the whole authority when there are no brackets.
    let after_host = authority.rsplit(']').next().unwrap_or(authority);
    if after_host.contains(':') {
        return split_host_port(authority);
    }
    if authority.is_empty() {
        return None;
    }
    Some(Address {
        host: authority.to_string(),
        port: 80,
    })
}

/// The host side of a `ports:` entry, "host:container" or a bare port.
fn published(entry: &str) -> Option<Address> {
    let host_port = entry.split(':').next()?;
    Some(Address {
        host: LOCALHOST.to_string(),
        port: host_port.parse().ok()?,
    })
}

/// Replace the references in one value. A reference is `${service.field}`;
/// anything else in braces, `${HOME}` say, is not one and is left as it is.
/// `$${service.field}` is the way to write a reference out literally.
fn resolve(value: &str, addresses: &HashMap<String, Option<Address>>) -> Result<String, String> {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(at) = rest.find("${") {
        let Some(len) = rest[at + 2..].find('}') else {
            break;
        };
        let inner = &rest[at + 2..at + 2 + len];
        let after = &rest[at + 2 + len + 1..];
        let Some((service, field)) = reference(inner) else {
            out.push_str(&rest[..at + 2]);
            rest = &rest[at + 2..];
            continue;
        };
        if rest[..at].ends_with('$') {
            // Escaped: drop the extra `$` and keep the rest as written.
            out.push_str(&rest[..at - 1]);
            out.push_str(&rest[at..at + 2 + len + 1]);
        } else {
            out.push_str(&rest[..at]);
            out.push_str(&lookup(service, field, addresses)?);
        }
        rest = after;
    }
    out.push_str(rest);
    Ok(out)
}

/// Split `service.field` if that is the shape of what the braces hold.
fn reference(inner: &str) -> Option<(&str, &str)> {
    let (service, field) = inner.split_once('.')?;
    let name = |s: &str, extra: &[char]| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
    };
    (name(service, &['-', '_']) && name(field, &['_'])).then_some((service, field))
}

fn lookup(
    service: &str,
    field: &str,
    addresses: &HashMap<String, Option<Address>>,
) -> Result<String, String> {
    let Some(address) = addresses.get(service) else {
        return Err(format!(
            "${{{service}.{field}}} names no service in this stack"
        ));
    };
    let Some(address) = address else {
        return Err(format!(
            "${{{service}.{field}}}: '{service}' declares no address; give it a ready.tcp, a ready.http or a ports entry"
        ));
    };
    match field {
        "host" => Ok(address.host.clone()),
        "port" => Ok(address.port.to_string()),
        _ => Err(format!(
            "${{{service}.{field}}}: unknown field '{field}', expected host or port"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stack(yaml: &str) -> anyhow::Result<ArigConfig> {
        let mut config: ArigConfig = serde_yaml::from_str(yaml).expect("the test config parses");
        resolve_env(&mut config)?;
        Ok(config)
    }

    fn env_of(yaml: &str, service: &str, key: &str) -> String {
        stack(yaml).expect("references resolve").services[service].env[key].clone()
    }

    fn refused(yaml: &str) -> String {
        match stack(yaml) {
            Ok(_) => panic!("the config must be refused"),
            Err(err) => err.to_string(),
        }
    }

    const DB: &str = "services:\n  db:\n    command: db\n    ready:\n      tcp: 127.0.0.1:5432\n";

    #[test]
    fn a_reference_takes_the_address_of_the_readiness_probe() {
        let yaml = format!(
            "{DB}  api:\n    command: api\n    env:\n      DATABASE_URL: postgres://${{db.host}}:${{db.port}}/app\n"
        );
        assert_eq!(
            env_of(&yaml, "api", "DATABASE_URL"),
            "postgres://127.0.0.1:5432/app"
        );
    }

    #[test]
    fn an_http_probe_gives_its_authority_and_defaults_the_port() {
        let yaml = "services:\n  web:\n    command: web\n    ready:\n      http: http://localhost:8080/healthz\n  bare:\n    command: bare\n    ready:\n      http: http://example.internal\n  api:\n    command: api\n    env:\n      WEB: ${web.host}:${web.port}\n      BARE: ${bare.host}:${bare.port}\n";
        assert_eq!(env_of(yaml, "api", "WEB"), "localhost:8080");
        assert_eq!(env_of(yaml, "api", "BARE"), "example.internal:80");
    }

    #[test]
    fn a_published_port_is_reached_on_localhost() {
        let yaml = "services:\n  cache:\n    runtime: docker\n    image: redis\n    ports: [\"16379:6379\"]\n  api:\n    command: api\n    env:\n      CACHE: ${cache.host}:${cache.port}\n";
        assert_eq!(env_of(yaml, "api", "CACHE"), "127.0.0.1:16379");
    }

    #[test]
    fn the_probe_wins_over_a_published_port() {
        let yaml = "services:\n  db:\n    runtime: docker\n    image: pg\n    ports: [\"5432:5432\"]\n    ready:\n      tcp: 10.0.0.5:6543\n  api:\n    command: api\n    env:\n      DB: ${db.host}:${db.port}\n";
        assert_eq!(env_of(yaml, "api", "DB"), "10.0.0.5:6543");
    }

    #[test]
    fn an_ipv6_literal_keeps_its_brackets() {
        let yaml = "services:\n  db:\n    command: db\n    ready:\n      tcp: \"[::1]:5432\"\n  api:\n    command: api\n    env:\n      DB: ${db.host}|${db.port}\n";
        assert_eq!(env_of(yaml, "api", "DB"), "[::1]|5432");
    }

    #[test]
    fn braces_that_are_not_a_reference_are_left_alone() {
        let yaml = format!(
            "{DB}  api:\n    command: api\n    env:\n      A: ${{HOME}}/x\n      B: a ${{ b\n      C: $${{db.port}} is ${{db.port}}\n      D: plain\n"
        );
        assert_eq!(env_of(&yaml, "api", "A"), "${HOME}/x");
        assert_eq!(env_of(&yaml, "api", "B"), "a ${ b");
        assert_eq!(env_of(&yaml, "api", "C"), "${db.port} is 5432");
        assert_eq!(env_of(&yaml, "api", "D"), "plain");
    }

    #[test]
    fn a_service_can_refer_to_itself_and_to_one_it_does_not_depend_on() {
        let yaml = format!(
            "{DB}    env:\n      PGPORT: ${{db.port}}\n  api:\n    command: api\n    env:\n      DB_PORT: ${{db.port}}\n"
        );
        assert_eq!(env_of(&yaml, "db", "PGPORT"), "5432");
        assert_eq!(env_of(&yaml, "api", "DB_PORT"), "5432");
    }

    #[test]
    fn a_reference_that_cannot_resolve_names_what_is_wrong() {
        let unknown =
            refused("services:\n  api:\n    command: api\n    env:\n      X: ${nobody.port}\n");
        assert!(unknown.contains("service 'api': env X"), "got: {unknown}");
        assert!(unknown.contains("names no service"), "got: {unknown}");

        let nowhere = refused(
            "services:\n  job:\n    command: job\n  api:\n    command: api\n    env:\n      X: ${job.port}\n",
        );
        assert!(nowhere.contains("declares no address"), "got: {nowhere}");

        let field = refused(&format!(
            "{DB}  api:\n    command: api\n    env:\n      X: ${{db.user}}\n"
        ));
        assert!(field.contains("unknown field 'user'"), "got: {field}");
    }
}
