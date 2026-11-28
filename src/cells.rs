//! Cells (CELLS.md): light sandboxes inside a box, one per stew, each with
//! its own dir, network namespace and dockerd. bento-cell
//! (tools/bento-cell.sh) does the work in the box; this is the CLI's side:
//! running it, its exit codes, and the host's list of a box's cells, so that
//! `cell ls` never boots a box.

use anyhow::Result;
use microsandbox::sandbox::Sandbox;
use serde::Serialize;

use crate::boxes;
use crate::exec;
use crate::fail::{self, fail};
use crate::guest::{self, CELL_TOOL};
use crate::instance::Instance;
use crate::names;
use crate::state::{self, Lock};

/// Run bento-cell with `args` (`args[1]` is the cell, if any); its exit
/// codes become bento's.
async fn tool(sb: &Sandbox, box_name: &str, args: &[&str]) -> Result<exec::Output> {
    let out = exec::script(sb, &format!("exec {CELL_TOOL} \"$@\""), args, &[]).await?;
    let cell = args.get(1).copied().unwrap_or("");
    let msg = || {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim();
        err.strip_prefix("bento-cell: ").unwrap_or(err).to_string()
    };
    match out.code {
        0 => Ok(out),
        3 => Err(fail::no_cell(box_name, cell)),
        4 => Err(fail(
            fail::EXISTS,
            format!("cell '{cell}' exists in box '{box_name}'"),
        )),
        code => Err(fail(
            fail::OTHER,
            format!("box '{box_name}': {} (bento-cell exit {code})", msg()),
        )),
    }
}

/// Record the box's cells (the caller holds its lock).
fn remember(instance: &Instance, box_name: &str, change: impl FnOnce(&mut state::BoxState)) {
    match state::load(instance, box_name) {
        Ok(Some(mut st)) => {
            change(&mut st);
            if let Err(e) = state::save(instance, &st) {
                eprintln!("bento: warning: {e:#}");
            }
        }
        Ok(None) => {}
        Err(e) => eprintln!("bento: warning: {e:#}"),
    }
}

#[derive(Serialize)]
pub struct Created {
    pub name: String,
    #[serde(rename = "box")]
    pub box_name: String,
    pub dir: String,
}

/// `cell create`: boots the box if it is stopped.
pub async fn create(
    instance: &Instance,
    box_name: &str,
    cell: &str,
    env: &[(String, String)],
) -> Result<Created> {
    names::check_box(box_name)?;
    names::check_cell(cell)?;
    let (sb, _st, _config, _lock) = boxes::ensure_running_locked(instance, box_name, false).await?;
    let kv: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let mut args = vec!["create", cell];
    args.extend(kv.iter().map(String::as_str));
    tool(&sb, box_name, &args).await?;
    remember(instance, box_name, |st| {
        st.cells.insert(cell.to_string());
    });
    Ok(Created {
        name: cell.to_string(),
        box_name: box_name.to_string(),
        dir: guest::cell_dir(cell),
    })
}

/// `cell rm`: boots the box if it is stopped (the cell's data is on its
/// disk). With `force`, a missing cell is fine and running processes are
/// stopped.
pub async fn rm(instance: &Instance, box_name: &str, cell: &str, force: bool) -> Result<()> {
    names::check_box(box_name)?;
    names::check_cell(cell)?;
    let (sb, _st, _config, _lock) = boxes::ensure_running_locked(instance, box_name, false).await?;
    let mut args = vec!["rm", cell];
    if force {
        args.push("--force");
    }
    tool(&sb, box_name, &args).await?;
    remember(instance, box_name, |st| {
        st.cells.remove(cell);
    });
    Ok(())
}

/// `cell stop`: nothing runs in the cells of a stopped box, so there it does
/// nothing (and never boots it). Holds the box's lock, as the other cell
/// commands do.
pub async fn stop(instance: &Instance, box_name: &str, cell: &str) -> Result<()> {
    names::check_cell(cell)?;
    names::check_box(box_name)?;
    let _lock = Lock::box_lock(instance, box_name)?;
    if let (_, Some(sb)) = boxes::if_running(instance, box_name).await? {
        tool(&sb, box_name, &["stop", cell]).await?;
    }
    Ok(())
}

#[derive(Serialize)]
pub struct CellView {
    pub name: String,
    pub dir: String,
    /// `up`, or `down` when the box is not running.
    pub state: &'static str,
}

/// `cell ls`: never boots the box. A stopped box's cells are the ones last
/// seen.
pub async fn ls(instance: &Instance, box_name: &str) -> Result<Vec<CellView>> {
    let (st, sb) = boxes::if_running(instance, box_name).await?;
    let (cells, state) = match sb {
        Some(sb) => {
            let out = tool(&sb, box_name, &["ls"]).await?;
            let cells: std::collections::BTreeSet<String> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| names::check_cell(l).is_ok())
                .map(str::to_string)
                .collect();
            // record them, unless a lifecycle command is busy with the box
            if cells != st.cells && !Lock::box_busy(instance, box_name)? {
                if let Ok(_l) = Lock::box_lock(instance, box_name) {
                    let seen = cells.clone();
                    remember(instance, box_name, |st| st.cells = seen);
                }
            }
            (cells, "up")
        }
        None => (st.cells, "down"),
    };
    Ok(cells
        .into_iter()
        .map(|name| CellView {
            dir: guest::cell_dir(&name),
            name,
            state,
        })
        .collect())
}

#[derive(Debug, PartialEq, Serialize, serde::Deserialize)]
pub struct PortEntry {
    /// None: declared without one (`ports: [8080]`).
    pub alias: Option<String>,
    pub port: u16,
    /// The repo whose `bento.yaml` declares it (`root`: the cell's own).
    pub repo: String,
    #[serde(default)]
    pub url: String,
}

/// `cell ports`: what the cell's `bento.yaml` files declare, as the proxy
/// reads them, with their URLs. Never boots the box: a stopped box's list is
/// empty.
pub async fn ports(instance: &Instance, box_name: &str, cell: &str) -> Result<Vec<PortEntry>> {
    names::check_cell(cell)?;
    let (st, sb) = boxes::if_running(instance, box_name).await?;
    let Some(sb) = sb else {
        return Ok(vec![]);
    };
    let out = tool(&sb, box_name, &["ports", cell]).await?;
    for w in String::from_utf8_lossy(&out.stderr).lines() {
        eprintln!("bento: {w}");
    }
    let proxy_port = st.boot.as_ref().map_or(0, |b| b.proxy_port);
    Ok(with_urls(&out.stdout, cell, proxy_port))
}

/// bento-proxy's `ports` lines, each with its URL: `<alias or port>.<cell>`,
/// or `<alias>.<repo>.<cell>` for an alias that more than one repo declares.
fn with_urls(lines: &[u8], cell: &str, proxy_port: u16) -> Vec<PortEntry> {
    let mut entries: Vec<PortEntry> = String::from_utf8_lossy(lines)
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let shared: Vec<String> = entries
        .iter()
        .filter_map(|e| e.alias.clone())
        .filter(|a| {
            entries
                .iter()
                .filter(|e| e.alias.as_ref() == Some(a))
                .count()
                > 1
        })
        .collect();
    for e in &mut entries {
        let label = match &e.alias {
            Some(a) if shared.contains(a) => format!("{a}.{}", e.repo),
            Some(a) => a.clone(),
            None => e.port.to_string(),
        };
        e.url = format!("http://{label}.{cell}.stew:{proxy_port}/");
    }
    entries
}

/// What `exec --cell` adds to a command's env, with the cell made sure to be
/// up: its `create -e`, then its DOCKER_HOST and BENTO_CELL.
pub async fn enter(sb: &Sandbox, box_name: &str, cell: &str) -> Result<Vec<(String, String)>> {
    let out = tool(sb, box_name, &["env", cell]).await?;
    let mut env = parse_env(&out.stdout);
    env.push(("DOCKER_HOST".into(), guest::cell_docker_host(cell)));
    env.push(("BENTO_CELL".into(), cell.into()));
    Ok(env)
}

/// A cell's recorded env: `K=V\0…`.
fn parse_env(out: &[u8]) -> Vec<(String, String)> {
    out.split(|b| *b == 0)
        .filter_map(|kv| {
            let kv = String::from_utf8_lossy(kv);
            let (k, v) = kv.split_once('=')?;
            names::is_env_name(k).then(|| (k.to_string(), v.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_env() {
        assert_eq!(
            parse_env(b"A=1\0B=x=y\0C=\0"),
            [
                ("A".to_string(), "1".to_string()),
                ("B".into(), "x=y".into()),
                ("C".into(), "".into())
            ]
        );
        assert!(parse_env(b"").is_empty());
        assert!(parse_env(b"noequals\0=v\0").is_empty());
    }

    #[test]
    fn port_urls() {
        let lines = br#"{"alias": null, "port": 8080, "repo": "root"}
{"alias": "web", "port": 5173, "repo": "app"}
{"alias": "api", "port": 3000, "repo": "app"}
{"alias": "api", "port": 3001, "repo": "lib"}
"#;
        let urls: Vec<String> = with_urls(lines, "c1", 7080)
            .into_iter()
            .map(|e| e.url)
            .collect();
        assert_eq!(
            urls,
            [
                "http://8080.c1.stew:7080/",
                "http://web.c1.stew:7080/",
                "http://api.app.c1.stew:7080/",
                "http://api.lib.c1.stew:7080/",
            ]
        );
        let e = &with_urls(lines, "c1", 7080)[0];
        assert_eq!(
            serde_json::to_string(e).unwrap(),
            r#"{"alias":null,"port":8080,"repo":"root","url":"http://8080.c1.stew:7080/"}"#
        );
    }

    #[test]
    fn the_cell_tool_parses() {
        let src = concat!(env!("CARGO_MANIFEST_DIR"), "/tools/bento-cell.sh");
        let out = std::process::Command::new("bash")
            .args(["-n", src])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
