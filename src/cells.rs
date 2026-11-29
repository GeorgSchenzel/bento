//! Cells: light sandboxes inside a box, one per stew, each with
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
    let mut argv = vec![CELL_TOOL];
    argv.extend(args);
    let out = exec::tool(sb, &argv, &[], None, false).await?;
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
    let (sb, st, _config, _lock) = boxes::ensure_booted(instance, box_name).await?;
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
    let (sb, st, _config, _lock) = boxes::ensure_booted(instance, box_name).await?;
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

/// `cell ls`: never boots the box. A running box's cells are what it says;
/// a stopped box's are its record's.
pub async fn ls(instance: &Instance, box_name: &str) -> Result<Vec<CellView>> {
    names::check_box(box_name)?;
    let (st, sb) = boxes::if_running(instance, box_name).await?;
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
/// namespace now, sorted, each once, with their URLs on the host (the
/// config's `url_port`). Never boots the box: a stopped box's list is empty.
pub async fn ports(instance: &Instance, box_name: &str, cell: &str) -> Result<Vec<PortView>> {
    names::check_cell(cell)?;
    names::check_box(box_name)?;
    let config = boxes::load_config(instance)?;
    let Some(sb) = boxes::if_running(instance, box_name).await?.1 else {
        return Ok(vec![]);
    };
    let out = tool(&sb, box_name, &["ports", cell]).await?;
    Ok(parse_ports(&out.stdout, cell, config.url_port))
}

/// bento-cell's `<port> <url>` lines; its URL is the box's own (the
/// proxy's port, what works in the box), so the host's is made here.
fn parse_ports(out: &[u8], cell: &str, url_port: u16) -> Vec<PortView> {
    String::from_utf8_lossy(out)
        .lines()
        .filter_map(|l| {
            let port: u16 = l.split_once(' ')?.0.parse().ok()?;
            Some(PortView {
                port,
                url: url(cell, port, url_port),
            })
        })
        .collect()
}

/// The URL of a cell's port through the box's proxy, on the host.
pub fn url(cell: &str, port: u16, url_port: u16) -> String {
    match url_port {
        80 => format!("http://{port}.{cell}.stew/"),
        p => format!("http://{port}.{cell}.stew:{p}/"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listening_ports() {
        assert_eq!(
            parse_ports(
                b"5173 http://5173.c.stew:7080/\n8080 http://8080.c.stew:7080/\nbad\n",
                "c",
                7080
            ),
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
        assert!(parse_ports(b"", "c", 7080).is_empty());
    }

    #[test]
    fn url_port() {
        // the host's port: 80 is none; the box's own line is not what's shown
        assert_eq!(
            parse_ports(b"8080 http://8080.c.stew:7080/\n", "c", 80)[0].url,
            "http://8080.c.stew/"
        );
        assert_eq!(url("my-cell", 5173, 7080), "http://5173.my-cell.stew:7080/");
        assert_eq!(url("my-cell", 5173, 8000), "http://5173.my-cell.stew:8000/");
    }

}
