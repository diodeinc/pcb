//! Routing the generated board: FreeRouting, and the passes around it that
//! make its result a board the rules accept.
//!
//! One attempt runs these in order, each on the board file in place:
//!
//! 1. [`guard::add`] rings what the router cannot see it must keep off.
//! 2. The router runs, on a DSN [`dsn::expose`] has given the bed's
//!    high-voltage clearances.
//! 3. [`repair::rip_up`] removes vias the router set too close to a pad or
//!    the edge and guards those pads; the router runs again, up to
//!    [`REPAIRS`] times.
//! 4. [`guard::remove`] takes the guards out.
//! 5. [`stitch::stitch`] ties the GND pours together with vias.
//! 6. [`stitch::unconnected`] and [`repair::violations`] score the result.
//!
//! FreeRouting occasionally reports a net complete while its session drops
//! one leg, more often under tight clearances; KiCad's connectivity of the
//! stitched board is the check, and a fresh attempt usually closes the gap.
//! The best attempt is kept.

use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::bed::Bed;
use crate::emit::Layers;
use crate::guard::{self, Rings};
use crate::script::Rules;
use crate::{dsn, place, repair, stitch};

/// Routes the board at a path in place. It must call the function it is
/// given on the DSN it exports, before routing it: KiCad's export cannot
/// carry every rule ([`dsn`]).
pub type Router<'a> = dyn Fn(&Path, &dyn Fn(&Path) -> Result<()>) -> Result<()> + 'a;

/// How many times a board with gaps or faults is routed afresh.
const ATTEMPTS: usize = 3;

/// How many times one attempt rips up offending vias and routes again.
/// FreeRouting does not always hold the clearance it is given at vias.
const REPAIRS: usize = 3;

/// What the kept attempt still lacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// Connections still open, by KiCad's connectivity.
    pub unconnected: usize,
    /// Vias too close to a pad or the board's edge.
    pub violations: usize,
}

/// Route the interposer board at `board` with `router`, and leave the best
/// attempt there. Fails, with the board as it was, when routing moved or
/// dropped a footprint: placement is not routing's to change.
pub fn route(board: &Path, bed: Bed, layers: Layers, router: &Router) -> Result<Outcome> {
    let rules = Rules::new(bed, layers);
    let read = || std::fs::read(board).with_context(|| format!("read {}", board.display()));
    let write = |contents: &[u8]| {
        std::fs::write(board, contents).with_context(|| format!("write {}", board.display()))
    };
    let generated = read()?;
    let poses = place::poses(&String::from_utf8_lossy(&generated));
    let uniform = layers.uniform_clearance(bed);
    // Over GND planes, FreeRouting is deterministic, so a rerun changes the
    // guards instead: unguarded GND pads first, then a via site reserved in
    // each, which reopens a pad sealed off unguarded but crowds other
    // boards.
    let (attempts, rings): (usize, fn(usize) -> Rings) = match layers {
        Layers::Four => (2, |attempt| {
            if attempt == 1 {
                Rings::None
            } else {
                Rings::Sites
            }
        }),
        Layers::Two | Layers::FourSignal => (ATTEMPTS, |_| Rings::Pour),
    };
    let run_router = || {
        router(board, &|dsn_path| {
            // A uniform clearance is the DSN's own already.
            match (uniform, bed.hv_clearance()) {
                (None, Some(hv)) => dsn::expose(dsn_path, hv),
                _ => Ok(()),
            }
        })
    };
    // Best attempt: fewest unconnected plus offending vias.
    let mut best: Option<(Outcome, Vec<u8>)> = None;
    for attempt in 1..=attempts {
        write(&generated)?;
        let sites = guard::add(board, rings(attempt), &rules)?;
        let mut routed = run_router();
        for _ in 0..REPAIRS {
            if routed.is_err() {
                break;
            }
            let ripped = repair::rip_up(board, &rules)?;
            if ripped == 0 {
                break;
            }
            anstream::println!(
                "{ripped} via{} too close to a pad or the edge; ripping up and rerouting",
                plural(ripped)
            );
            routed = run_router();
        }
        guard::remove(board, &rules)?;
        // Stitch whatever board state routing left behind — a partial
        // result published before a routing error still gets a coherent
        // GND — then surface the routing error.
        let vias = stitch::stitch(board, &sites, &rules)?;
        anstream::println!("✓ Stitched {vias} GND vias");
        routed?;
        let moved = place::moved(&poses, &String::from_utf8_lossy(&read()?));
        if !moved.is_empty() {
            write(&generated)?;
            bail!(
                "routing moved or dropped {}; the board is back as it was before routing",
                moved.join(", ")
            );
        }
        let outcome = Outcome {
            unconnected: stitch::unconnected(board)?,
            violations: repair::violations(board, &rules)?,
        };
        let cost = |outcome: &Outcome| outcome.unconnected + outcome.violations;
        if best
            .as_ref()
            .is_none_or(|(kept, _)| cost(&outcome) < cost(kept))
        {
            best = Some((outcome, read()?));
        }
        if cost(&outcome) == 0 {
            break;
        }
        if attempt < attempts {
            anstream::println!(
                "{} connection{} unconnected, {} via{} breaking clearance; rerouting (attempt {}/{attempts})",
                outcome.unconnected,
                plural(outcome.unconnected),
                outcome.violations,
                plural(outcome.violations),
                attempt + 1
            );
        }
    }
    let (outcome, routed) = best.expect("at least one attempt ran");
    write(&routed)?;
    if outcome.unconnected > 0 {
        eprintln!(
            "warning: {} connection{} still unconnected after {attempts} routing attempts",
            outcome.unconnected,
            plural(outcome.unconnected)
        );
    }
    if outcome.violations > 0 {
        eprintln!(
            "warning: {} via{} still too close to a pad or the board edge",
            outcome.violations,
            plural(outcome.violations)
        );
    }
    Ok(outcome)
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}
