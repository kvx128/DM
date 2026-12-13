//! The chunk timeline: the engine's [`Event::Asked`], [`Event::ChunkStarted`],
//! [`Event::ChunkDone`], [`Event::ChunkLeft`], [`Event::SteppedAside`] and
//! [`Event::NoCopyMetered`], as lines for a file (`dm get --timeline`), and what they
//! say about how the download ended: who brought the last chunk, and how long each
//! network had nothing left to do before it came.

use crate::engine::{Ask, Event};
use std::fmt;
use std::time::Duration;

/// The first line of a timeline file.
pub const CSV_HEADER: &str = "ms,event,network,server,worker,first,last,detail";

/// One line for a timeline file, or None for events that aren't part of it.
pub fn csv_line(e: &Event) -> Option<String> {
    let ms = |d: &Duration| format!("{:.1}", d.as_secs_f64() * 1000.0);
    let q = |s: &str| {
        if s.contains([',', '"', '\n']) {
            format!("\"{}\"", s.replace('"', "\"\""))
        } else {
            s.to_string()
        }
    };
    let line = match e {
        Event::Asked { at, network, server, worker, first, last, how } => {
            let how = match how {
                Ask::First => "first",
                Ask::Waiting => "waiting",
                Ask::Silent => "silent",
                Ask::Behind => "behind",
                Ask::Copy => "copy",
            };
            let server = q(server.as_deref().unwrap_or(""));
            format!("{},asked,{},{server},{worker},{first},{last},{how}", ms(at), q(network))
        }
        Event::ChunkStarted { at, network, worker, chunk, copy } => {
            format!("{},started,{},,{worker},{chunk},{chunk},{}", ms(at), q(network), if *copy { "copy" } else { "" })
        }
        Event::ChunkDone { at, network, server, worker, chunk, copy } => {
            let server = q(server.as_deref().unwrap_or(""));
            format!("{},done,{},{server},{worker},{chunk},{chunk},{}", ms(at), q(network), if *copy { "copy" } else { "" })
        }
        Event::ChunkLeft { at, network, worker, chunk, finished_elsewhere } => {
            let why = if *finished_elsewhere { "finished elsewhere" } else { "unfinished" };
            format!("{},left,{},,{worker},{chunk},{chunk},{why}", ms(at), q(network))
        }
        Event::SteppedAside { at, network, worker } => format!("{},stepped aside,{},,{worker},,,", ms(at), q(network)),
        Event::NoCopyMetered { at, network, worker, chunk } => {
            format!("{},no copy (metered),{},,{worker},{chunk},{chunk},", ms(at), q(network))
        }
        _ => return None,
    };
    Some(line)
}

/// The chunk that finished the download.
#[derive(Debug, Clone, PartialEq)]
pub struct LastChunk {
    pub chunk: usize,
    pub network: String,
    pub worker: usize,
    /// When the request that brought it was sent (None: not in the timeline).
    pub asked: Option<Duration>,
    /// When its bytes began arriving on that connection.
    pub started: Option<Duration>,
    pub done: Duration,
    /// Brought by an endgame copy.
    pub copy: bool,
}

/// One network's part in the ending.
#[derive(Debug, Clone, PartialEq)]
pub struct NetworkEnding {
    pub network: String,
    /// Chunks it finished.
    pub chunks: usize,
    /// When it last finished or let go of a chunk: from then on it had nothing in
    /// hand. None: it never had any.
    pub last_busy: Option<Duration>,
    /// How long before the end it had nothing in hand.
    pub idle: Duration,
    /// Times one of its connections stepped aside near the end.
    pub stepped_aside: usize,
    /// Chunks it would have copied but for being metered.
    pub no_copy: usize,
    /// Endgame copies it was asked for, and how many of them finished the chunk.
    pub copies: usize,
    pub copies_won: usize,
}

/// How a download ended, from its timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct Ending {
    /// When the last chunk finished.
    pub end: Duration,
    pub last: LastChunk,
    pub networks: Vec<NetworkEnding>,
}

/// How the download ended, or None if no chunk finished.
pub fn ending(events: &[Event]) -> Option<Ending> {
    let mut networks: Vec<NetworkEnding> = Vec::new();
    let mut net = |name: &str| -> usize {
        match networks.iter().position(|n| n.network == name) {
            Some(i) => i,
            None => {
                networks.push(NetworkEnding {
                    network: name.to_string(),
                    chunks: 0,
                    last_busy: None,
                    idle: Duration::ZERO,
                    stepped_aside: 0,
                    no_copy: 0,
                    copies: 0,
                    copies_won: 0,
                });
                networks.len() - 1
            }
        }
    };
    let mut indices = Vec::with_capacity(events.len());
    for e in events {
        indices.push(match e {
            Event::Asked { network, .. }
            | Event::ChunkStarted { network, .. }
            | Event::ChunkDone { network, .. }
            | Event::ChunkLeft { network, .. }
            | Event::SteppedAside { network, .. }
            | Event::NoCopyMetered { network, .. } => Some(net(network)),
            _ => None,
        });
    }
    let mut last: Option<LastChunk> = None;
    for (e, i) in events.iter().zip(&indices) {
        let Some(i) = *i else { continue };
        let n = &mut networks[i];
        let busy = |n: &mut NetworkEnding, at: Duration| n.last_busy = Some(n.last_busy.map_or(at, |b| b.max(at)));
        match e {
            Event::Asked { how: Ask::Copy, .. } => n.copies += 1,
            Event::ChunkDone { at, network, worker, chunk, copy, .. } => {
                n.chunks += 1;
                if *copy {
                    n.copies_won += 1;
                }
                busy(n, *at);
                if last.as_ref().is_none_or(|l| *at >= l.done) {
                    last = Some(LastChunk {
                        chunk: *chunk,
                        network: network.clone(),
                        worker: *worker,
                        asked: None,
                        started: None,
                        done: *at,
                        copy: *copy,
                    });
                }
            }
            Event::ChunkLeft { at, .. } => busy(n, *at),
            Event::SteppedAside { .. } => n.stepped_aside += 1,
            Event::NoCopyMetered { .. } => n.no_copy += 1,
            _ => {}
        }
    }
    let mut last = last?;
    // The request and the start that led to it: the latest before it was done.
    for e in events {
        match e {
            Event::Asked { at, worker, first, last: l, .. }
                if *worker == last.worker && (*first..=*l).contains(&last.chunk) && *at <= last.done =>
            {
                last.asked = Some(last.asked.map_or(*at, |a: Duration| a.max(*at)));
            }
            Event::ChunkStarted { at, worker, chunk, .. }
                if *worker == last.worker && *chunk == last.chunk && *at <= last.done =>
            {
                last.started = Some(last.started.map_or(*at, |s: Duration| s.max(*at)));
            }
            _ => {}
        }
    }
    let end = last.done;
    for n in &mut networks {
        n.idle = n.last_busy.map_or(end, |b| end.saturating_sub(b));
    }
    Some(Ending { end, last, networks })
}

impl fmt::Display for Ending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = |d: Duration| format!("{:.2} s", d.as_secs_f64());
        let l = &self.last;
        write!(f, "The last chunk ({}) came over {}", l.chunk, l.network)?;
        if l.copy {
            write!(f, " as an endgame copy")?;
        }
        write!(f, ": ")?;
        if let Some(a) = l.asked {
            write!(f, "asked for at {}, ", s(a))?;
        }
        if let Some(st) = l.started {
            write!(f, "began at {}, ", s(st))?;
        }
        writeln!(f, "done at {}.", s(l.done))?;
        for n in &self.networks {
            write!(f, "  {}: {} chunks", n.network, n.chunks)?;
            match n.last_busy {
                Some(_) if n.idle.is_zero() => write!(f, ", busy to the end")?,
                Some(_) => write!(f, ", nothing to do for the last {}", s(n.idle))?,
                None => write!(f, ", never had a chunk")?,
            }
            if n.stepped_aside > 0 {
                write!(f, "; stepped aside {}×", n.stepped_aside)?;
            }
            if n.copies > 0 {
                write!(f, "; {} endgame copies ({} finished first)", n.copies, n.copies_won)?;
            }
            if n.no_copy > 0 {
                write!(f, "; didn't copy {} slower chunks (metered)", n.no_copy)?;
            }
            writeln!(f)?;
        }
        Ok(())
    }
}
