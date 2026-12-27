//! The `ps` table.

use arig_core::protocol::{self, ServiceSnapshot};
use std::time::Duration;

/// Print rows of the `ps` table. `all` is the whole stack, which a row's note
/// about its dependencies is read from.
pub fn print_ps(rows: &[ServiceSnapshot], all: &[ServiceSnapshot]) {
    for line in render_ps(rows, all) {
        println!("{line}");
    }
}

/// The `ps` table, header first. Every column is as wide as the widest thing
/// in it, header included, since a value wider than its header would push
/// everything after it out of line.
fn render_ps(services: &[ServiceSnapshot], all: &[ServiceSnapshot]) -> Vec<String> {
    let width = |header: &str, values: &mut dyn Iterator<Item = usize>| {
        values.max().unwrap_or(0).max(header.len())
    };
    let name_w = width("NAME", &mut services.iter().map(|s| s.name.len()));
    let kind_w = width("KIND", &mut services.iter().map(|s| s.kind.len()));
    let status_w = width("STATUS", &mut services.iter().map(|s| s.status.len()));
    let ready_w = width(
        "READY",
        &mut services.iter().map(|s| s.ready.as_str().len()),
    );

    // A supervisor from before these existed reports none of them, and its
    // table is printed the way it always was rather than with empty columns.
    let uptimes: Vec<String> = services.iter().map(uptime).collect();
    let notes: Vec<String> = services.iter().map(|s| note(s, all)).collect();
    let show_desired = services.iter().any(|s| s.desired.is_some());
    // Only worth a column once something has actually been restarted.
    let show_restarts = services.iter().any(|s| s.restarts > 0);
    let show_uptime = services.iter().any(|s| s.uptime_secs.is_some());
    let show_note = notes.iter().any(|n| !n.is_empty());
    let desired_w = width(
        "DESIRED",
        &mut services
            .iter()
            .map(|s| s.desired.as_deref().unwrap_or("-").len()),
    );
    let restarts_w = width(
        "RESTARTS",
        &mut services.iter().map(|s| s.restarts.to_string().len()),
    );
    let uptime_w = width("UPTIME", &mut uptimes.iter().map(String::len));

    let mut header = format!(
        "{:<name_w$}  {:>4}  {:>7}  {:<kind_w$}  {:<status_w$}  {:<ready_w$}",
        "NAME", "WAVE", "PID", "KIND", "STATUS", "READY",
    );
    if show_desired {
        header.push_str(&format!("  {:<desired_w$}", "DESIRED"));
    }
    if show_restarts {
        header.push_str(&format!("  {:>restarts_w$}", "RESTARTS"));
    }
    if show_uptime {
        header.push_str(&format!("  {:>uptime_w$}", "UPTIME"));
    }
    if show_note {
        header.push_str("  NOTE");
    }

    let mut table = vec![header.trim_end().to_string()];
    for (i, s) in services.iter().enumerate() {
        let pid = match s.pid {
            Some(pid) => pid.to_string(),
            None => "-".to_string(),
        };
        let mut row = format!(
            "{:<name_w$}  {:>4}  {:>7}  {:<kind_w$}  {:<status_w$}  {:<ready_w$}",
            s.name,
            s.wave,
            pid,
            s.kind,
            s.status,
            s.ready.as_str(),
        );
        if show_desired {
            row.push_str(&format!(
                "  {:<desired_w$}",
                s.desired.as_deref().unwrap_or("-")
            ));
        }
        if show_restarts {
            row.push_str(&format!("  {:>restarts_w$}", s.restarts));
        }
        if show_uptime {
            row.push_str(&format!("  {:>uptime_w$}", uptimes[i]));
        }
        if show_note {
            row.push_str(&format!("  {}", notes[i]));
        }
        table.push(row.trim_end().to_string());
    }
    table
}

fn uptime(service: &ServiceSnapshot) -> String {
    match service.uptime_secs {
        Some(secs) => humantime::format_duration(Duration::from_secs(secs)).to_string(),
        None => "-".to_string(),
    }
}

/// What is off about a service's dependencies. Stopping one deliberately
/// leaves its dependents running, so the row is the only place that shows the
/// connection. A oneshot that completed is the ordinary case rather than
/// something to report, and has no row at all in an older supervisor's answer.
fn note(service: &ServiceSnapshot, all: &[ServiceSnapshot]) -> String {
    service
        .depends_on
        .iter()
        .filter_map(|dep| all.iter().find(|s| &s.name == dep))
        .filter(|dep| dep.status != protocol::RUNNING && dep.status != protocol::COMPLETED)
        .map(|dep| format!("dep '{}' {}", dep.name, dep.status))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use arig_core::protocol::Readiness;

    fn row(name: &str, status: &str, depends_on: &[&str]) -> ServiceSnapshot {
        ServiceSnapshot {
            name: name.to_string(),
            kind: "service".to_string(),
            wave: 0,
            pid: Some(1),
            status: status.to_string(),
            ready: Readiness::Unchecked,
            desired: Some("up".to_string()),
            restarts: 0,
            uptime_secs: None,
            depends_on: depends_on.iter().map(|d| d.to_string()).collect(),
        }
    }

    /// `pending` is wider than the `READY` heading, and every column after it
    /// used to be pushed out of line on the row that carried it.
    #[test]
    fn a_value_wider_than_its_heading_keeps_the_table_aligned() {
        let mut waiting = row("api", "running", &[]);
        waiting.ready = Readiness::Pending;
        waiting.restarts = 3;
        waiting.uptime_secs = Some(90);
        let rows = [row("db", "running", &[]), waiting];

        assert_eq!(
            render_ps(&rows, &rows).join("\n"),
            concat!(
                "NAME  WAVE      PID  KIND     STATUS   READY    DESIRED  RESTARTS  UPTIME\n",
                "db       0        1  service  running  -        up              0       -\n",
                "api      0        1  service  running  pending  up              3  1m 30s",
            )
        );
    }

    #[test]
    fn a_stopped_dependency_is_reported_on_its_dependents_row() {
        let rows = [row("db", "stopped", &[]), row("api", "running", &["db"])];

        assert_eq!(note(&rows[1], &rows), "dep 'db' stopped");
    }

    #[test]
    fn an_untouched_stack_has_nothing_to_note() {
        let rows = [row("db", "running", &[]), row("api", "running", &["db"])];

        assert!(rows.iter().all(|r| note(r, &rows).is_empty()));
    }

    #[test]
    fn a_oneshot_is_only_noted_when_it_failed() {
        let api = row("api", "running", &["migrate"]);
        let ran = |status| [row("migrate", status, &[]), api.clone()];

        assert!(note(&api, &ran("completed")).is_empty());
        assert_eq!(
            note(&api, &ran("exit status: 2")),
            "dep 'migrate' exit status: 2"
        );
    }

    /// What a supervisor that dropped the rows of completed oneshots reports.
    #[test]
    fn a_dependency_that_left_no_row_is_not_a_note() {
        let rows = [row("api", "running", &["migrate"])];

        assert!(note(&rows[0], &rows).is_empty());
    }
}
