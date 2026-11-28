//! Cells (CELLS.md): light sandboxes inside a box, one per stew, each with
//! its own dir, network namespace and dockerd. bento-cell
//! (tools/bento-cell.sh) does the work in the box; this is the CLI's side:
//! running it and its exit codes. The box is the truth about its cells; the
//! box's record keeps their names for listing a stopped box.

use anyhow::Result;
use microsandbox::sandbox::Sandbox;
use serde::Serialize;

use crate::boxes;
use crate::exec;
use crate::fail::{self, fail};
use crate::guest::{self, CELL_TOOL};
use crate::instance::Instance;
use crate::names;
use crate::state::{self, BoxState, Lock};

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

/// `cell create`: boots the box if it is stopped.
pub async fn create(
    instance: &Instance,
    box_name: &str,
    cell: &str,
    env: &[(String, String)],
) -> Result<()> {
    names::check_cell(cell)?;
    let (sb, st, _config, _lock) = boxes::ensure_running_locked(instance, box_name, false).await?;
    let kv: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let mut args = vec!["create", cell];
    args.extend(kv.iter().map(String::as_str));
    tool(&sb, box_name, &args).await?;
    note(instance, st, cell, true)
}

/// The box's record of its cells, after one was made or removed.
fn note(instance: &Instance, mut st: BoxState, cell: &str, present: bool) -> Result<()> {
    st.cells.retain(|c| c != cell);
    if present {
        st.cells.push(cell.to_string());
        st.cells.sort();
    }
    state::save(instance, &st)
}

/// `cell rm`: boots the box if it is stopped (the cell's data is on its
/// disk). With `force`, a missing cell is fine and running processes are
/// stopped.
pub async fn rm(instance: &Instance, box_name: &str, cell: &str, force: bool) -> Result<()> {
    names::check_cell(cell)?;
    let (sb, st, _config, _lock) = boxes::ensure_running_locked(instance, box_name, false).await?;
    let mut args = vec!["rm", cell];
    if force {
        args.push("--force");
    }
    tool(&sb, box_name, &args).await?;
    note(instance, st, cell, false)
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
    /// `up`: its box runs; `down`: it doesn't (a cell has no state of its own).
    pub state: &'static str,
}

/// `cell ls`: never boots the box. A running box's cells are what it says,
/// and its record is brought in line with that (unless another command
/// holds the box's lock: that one writes the record); a stopped box's are
/// its record's.
pub async fn ls(instance: &Instance, box_name: &str) -> Result<Vec<CellView>> {
    names::check_box(box_name)?;
    let lock = Lock::try_box_lock(instance, box_name)?;
    let (mut st, sb) = boxes::if_running(instance, box_name).await?;
    let Some(sb) = sb else {
        return Ok(views(&st.cells, "down"));
    };
    let out = tool(&sb, box_name, &["ls"]).await?;
    let mut cells: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| names::check_cell(l).is_ok())
        .map(str::to_string)
        .collect();
    cells.sort();
    if lock.is_some() && cells != st.cells {
        st.cells.clone_from(&cells);
        state::save(instance, &st)?;
    }
    Ok(views(&cells, "up"))
}

fn views(cells: &[String], state: &'static str) -> Vec<CellView> {
    cells
        .iter()
        .map(|name| CellView {
            name: name.clone(),
            dir: guest::cell_dir(name),
            state,
        })
        .collect()
}

/// A port something listens on in a cell, with its URL through the box's
/// proxy.
#[derive(Debug, PartialEq, Serialize)]
pub struct PortView {
    pub port: u16,
    pub url: String,
}

/// `cell ports`: the TCP ports something listens on in the cell's network
/// namespace now, sorted, each once. Never boots the box: a stopped box's
/// list is empty.
pub async fn ports(instance: &Instance, box_name: &str, cell: &str) -> Result<Vec<PortView>> {
    names::check_cell(cell)?;
    names::check_box(box_name)?;
    let Some(sb) = boxes::if_running(instance, box_name).await?.1 else {
        return Ok(vec![]);
    };
    let out = tool(&sb, box_name, &["ports", cell]).await?;
    Ok(parse_ports(&out.stdout))
}

/// bento-cell's `<port> <url>` lines.
fn parse_ports(out: &[u8]) -> Vec<PortView> {
    String::from_utf8_lossy(out)
        .lines()
        .filter_map(|l| {
            let (port, url) = l.split_once(' ')?;
            Some(PortView {
                port: port.parse().ok()?,
                url: url.to_string(),
            })
        })
        .collect()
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
    fn listening_ports() {
        assert_eq!(
            parse_ports(b"5173 http://5173.c.stew:7080/\n8080 http://8080.c.stew:7080/\nbad\n"),
            [
                PortView {
                    port: 5173,
                    url: "http://5173.c.stew:7080/".into()
                },
                PortView {
                    port: 8080,
                    url: "http://8080.c.stew:7080/".into()
                }
            ]
        );
        assert!(parse_ports(b"").is_empty());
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
