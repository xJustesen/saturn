//! Code inspection (`gd`, `gr`, `K`): a sidecar Python process runs jedi on
//! the kernel's own interpreter, so it resolves names against the kernel's
//! packages without touching the kernel (it works unrun and while busy).

use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::{self, UnboundedSender};

use crate::app::AppEvent;

const SCRIPT: &str = include_str!("../assets/inspect_sidecar.py");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Definition,
    References,
    Peek,
}

impl Op {
    fn wire(self) -> &'static str {
        match self {
            Op::Definition => "definition",
            Op::References => "references",
            Op::Peek => "peek",
        }
    }
}

/// A place in the notebook (`cell`, an index into its cells) or in a file.
#[derive(Clone, Debug, Deserialize)]
pub struct Location {
    #[serde(default)]
    pub cell: Option<usize>,
    #[serde(default)]
    pub path: Option<PathBuf>,
    pub row: usize,
    pub col: usize,
    /// The line at that place.
    #[serde(default)]
    pub text: String,
}

impl Location {
    /// `cell 3:12` or `core/frame.py:512`.
    pub fn label(&self) -> String {
        let row = self.row + 1;
        match (&self.path, self.cell) {
            (Some(p), _) => {
                let tail: PathBuf = p.components().rev().take(2).collect::<Vec<_>>().into_iter().rev().collect();
                format!("{}:{row}", tail.display())
            }
            (None, Some(cell)) => format!("cell {}:{row}", cell + 1),
            (None, None) => String::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct Peek {
    /// The signature, or the defining statement.
    pub title: String,
    pub doc: String,
    pub source: String,
    pub location: Option<Location>,
}

#[derive(Debug)]
pub enum Reply {
    Locations(Vec<Location>),
    Peek(Option<Peek>),
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    locations: Option<Vec<Location>>,
    #[serde(default)]
    peek: Option<Peek>,
    #[serde(default)]
    error: Option<String>,
    /// The sidecar cannot work at all (no jedi).
    #[serde(default)]
    fatal: Option<String>,
}

/// The cursor a request is about: a cell index, and a row and column in it.
#[derive(Clone, Copy, Debug)]
pub struct Cursor {
    pub cell: usize,
    pub row: usize,
    pub col: usize,
}

pub struct Inspector {
    tx: UnboundedSender<AppEvent>,
    req_tx: Option<mpsc::UnboundedSender<Value>>,
    /// The interpreter the running sidecar was started with.
    python: String,
    next_id: u64,
}

impl Inspector {
    pub fn new(tx: UnboundedSender<AppEvent>) -> Self {
        Inspector { tx, req_tx: None, python: String::new(), next_id: 1 }
    }

    /// Ask about the name at `at`; the answer is an [`AppEvent::Inspect`]
    /// carrying the returned id. `cells` are the code cells, by index.
    pub fn request(&mut self, python: &str, op: Op, cells: &[(usize, String)], at: Cursor, dir: &Path) -> u64 {
        if self.python != python || self.req_tx.as_ref().is_none_or(|t| t.is_closed()) {
            let (req_tx, req_rx) = mpsc::unbounded_channel();
            tokio::spawn(run_sidecar(python.to_string(), req_rx, self.tx.clone()));
            self.req_tx = Some(req_tx);
            self.python = python.to_string();
        }
        let id = self.next_id;
        self.next_id += 1;
        let cells: Vec<Value> = cells.iter().map(|(index, source)| json!({"index": index, "source": source})).collect();
        let req = json!({
            "id": id, "op": op.wire(), "cells": cells,
            "cell": at.cell, "row": at.row, "col": at.col, "dir": dir,
        });
        if let Some(req_tx) = &self.req_tx {
            let _ = req_tx.send(req);
        }
        id
    }
}

fn reply(resp: Response) -> Result<Reply, String> {
    match (resp.error, resp.locations) {
        (Some(e), _) => Err(e),
        (None, Some(locations)) => Ok(Reply::Locations(locations)),
        (None, None) => Ok(Reply::Peek(resp.peek)),
    }
}

async fn run_sidecar(python: String, mut req_rx: mpsc::UnboundedReceiver<Value>, tx: UnboundedSender<AppEvent>) {
    let fatal = |e: String| {
        let _ = tx.send(AppEvent::Inspect { id: None, result: Err(e) });
    };
    let child = tokio::process::Command::new(&python)
        .args(["-c", SCRIPT])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return fatal(format!("cannot start {python}: {e}")),
    };
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
    loop {
        tokio::select! {
            req = req_rx.recv() => {
                let Some(req) = req else { break };
                if stdin.write_all(format!("{req}\n").as_bytes()).await.is_err() {
                    break;
                }
            }
            line = lines.next_line() => {
                let Ok(Some(line)) = line else {
                    fatal("code inspection stopped".into());
                    break;
                };
                match serde_json::from_str::<Response>(&line) {
                    Ok(Response { fatal: Some(e), .. }) => {
                        fatal(e);
                        break;
                    }
                    Ok(resp) => {
                        let _ = tx.send(AppEvent::Inspect { id: Some(resp.id), result: reply(resp) });
                    }
                    Err(e) => tracing::warn!("inspect sidecar: bad line: {e}"),
                }
            }
        }
    }
}
