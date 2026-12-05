use std::env::args;
use std::fs;
use std::process::{Child, Command};
use std::thread;
use std::time::Duration;

/// The e2e binaries grouped by backend (redis, mongodb, postgres).
///
/// The groups run in parallel, each one with its own port range.
/// The binaries of a group run one after the other.
const GROUPS: &[&[&str]] = &[
    &[
        "fred-e2e",
        "fred-e2e-msgpack",
        "redis-e2e",
        "redis-e2e-msgpack",
        "redis-cluster-e2e",
        "redis-cluster-e2e-msgpack",
        "fred-cluster-e2e",
        "fred-cluster-e2e-msgpack",
    ],
    &[
        "mongodb-ttl-e2e",
        "mongodb-ttl-e2e-msgpack",
        "mongodb-capped-e2e",
        "mongodb-capped-e2e-msgpack",
    ],
    &[
        "sqlx-e2e",
        "sqlx-e2e-msgpack",
        "tokio-postgres-e2e",
        "tokio-postgres-e2e-msgpack",
    ],
];
const EXEC_SUFFIX: &str = if cfg!(windows) { ".exe" } else { "" };
const LOG_DIR: &str = "e2e/adapter/logs";
/// The first port of the first group.
const BASE_PORT: u16 = 3000;
/// The gap between the first port of two consecutive groups.
const GROUP_PORT_RANGE: u16 = 10;
/// The number of servers spawned for each binary.
const SERVER_COUNT: u16 = 3;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let bin_filter = args().nth(1).unwrap_or("".to_string());
    println!("binary target filter: {}", bin_filter);

    if fs::exists(LOG_DIR)? {
        fs::remove_dir_all(LOG_DIR)?;
    }
    fs::create_dir_all(LOG_DIR)?;

    // run every group in parallel and collect the first failed target of each of them
    let failed: Vec<&str> = thread::scope(|s| {
        let handles: Vec<_> = (0u16..)
            .zip(GROUPS)
            .map(|(i, group)| {
                let base_port = BASE_PORT + i * GROUP_PORT_RANGE;
                let bin_filter = bin_filter.as_str();
                s.spawn(move || run_group(group, base_port, bin_filter))
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| handle.join().unwrap())
            .collect()
    });

    if !failed.is_empty() {
        return Err(format!("Could not run node client e2e test: {}", failed.join(", ")).into());
    }
    println!("All tests passed!");

    Ok(())
}

/// Run the targets of a group one after the other and stop at the first failure.
/// Returns the failed target if any.
fn run_group(group: &[&'static str], base_port: u16, bin_filter: &str) -> Option<&'static str> {
    group
        .iter()
        .copied()
        .filter(|name| name.contains(bin_filter))
        .find(|target| !run(target, base_port))
}

/// Run the test suite against a target. Returns `true` if it succeeded.
fn run(target: &'static str, base_port: u16) -> bool {
    let parser = if target.ends_with("msgpack") {
        "msgpack"
    } else {
        "json"
    };

    let ports = base_port..base_port + SERVER_COUNT;
    let mut children: Vec<Child> = ports.clone().map(|port| run_server(target, port)).collect();

    std::thread::sleep(Duration::from_millis(200));

    let ports: Vec<String> = ports.map(|port| port.to_string()).collect();
    let child = Command::new("node")
        .arg("--test-reporter=spec")
        .arg("--test")
        .arg("e2e/adapter/client.ts")
        .env("PORTS", ports.join(","))
        .env("PARSER", parser)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("Failed to run cargo build");
    let output = child.wait_with_output().unwrap();
    children.iter_mut().for_each(|c| {
        c.kill().ok();
    });
    println!(
        "{target} output with status: {}\n {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.status.success()
}

fn run_server(target: &'static str, port: u16) -> Child {
    println!("Running {} with port {}", target, port);
    let mode = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let path = format!("target/{}/{}{}", mode, target, EXEC_SUFFIX);
    let log = std::fs::File::create(format!("e2e/adapter/logs/{}-{}.log", target, port)).unwrap();
    Command::new(path)
        .env("PORT", port.to_string())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .expect("Failed to run command")
}
