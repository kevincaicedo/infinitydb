//! A leg's connections placed over the node's cells.
//!
//! The cells share one port through a `SO_REUSEPORT` group, and the kernel
//! hands each new connection to one cell's listener by a hash of its
//! addresses and ports, so the split of a leg's connections over the cells
//! is drawn anew at every boot. On a row whose commands cross cells the cell
//! holding more connections caps the node's throughput: that draw, not the
//! build, decides the leg.
//!
//! A placed leg connects its connections one at a time, before its clock
//! starts, and asks each, on that connection, `INFO server` for its `cell:`.
//! Under [`Placement::Balance`] it keeps a connection while that cell holds
//! fewer than its share ([`shares`]) and otherwise closes it and connects
//! again, a bounded number of times a connection; under
//! [`Placement::Observe`] it keeps every connection where the kernel put it
//! and reports the split drawn. A leg judged by its placement is even when
//! every cell holds its share ([`Split::uneven`]).

use std::fmt;
use std::net::TcpStream;
use std::num::NonZeroUsize;

use crate::resp::{connect, parse_info, request_bounded};

/// The `INFO server` reply's byte budget: the section is a few hundred
/// bytes; a longer reply fails the connect.
const INFO_REPLY_BYTES_MAX: usize = 64 * 1024;

/// Connects one connection may make, per cell of the node, before its leg
/// fails [`SplitError::Unbalanced`]. While a cell is under its share, a
/// fair spread lands a connect on one with probability 1 / cells at least,
/// so a fair node fails a connection with probability under
/// (1 − 1/cells)^(64 · cells) < e⁻⁶⁴.
const CONNECTS_PER_CELL_MAX: usize = 64;

/// How a placed leg treats the cell the kernel gives a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// Keep a connection while its cell holds fewer than its share; else
    /// close it and connect again.
    Balance,
    /// Keep every connection where it lands: the kernel's draw, reported.
    Observe,
}

/// A leg's connections placed over the node's cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellSplit {
    /// The node's cell count; each connection's `INFO server` must say the
    /// same.
    pub cells: NonZeroUsize,
    pub placement: Placement,
}

/// Each cell's share of `conns` connections, by cell id: `conns / cells`,
/// and one more on each of the first `conns % cells` cells. The shares sum
/// to `conns` and differ by one at most, and the cells that hold the
/// remainder are fixed, so two legs of one shape place alike.
pub fn shares(conns: usize, cells: NonZeroUsize) -> Vec<usize> {
    let (each, remainder) = (conns / cells.get(), conns % cells.get());
    (0..cells.get()).map(|cell| each + usize::from(cell < remainder)).collect()
}

/// The admission rule: a connection on `cell` is kept while the cell holds
/// fewer connections than its share.
fn admits(held: &[usize], shares: &[usize], cell: usize) -> bool {
    debug_assert_eq!(held.len(), shares.len());
    held[cell] < shares[cell]
}

/// The connections each cell held, by cell id: one entry a cell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Split {
    cells: NonZeroUsize,
    held: Vec<usize>,
}

impl Split {
    /// A split read elsewhere; `None` for one of no cell.
    #[cfg(test)]
    pub(crate) fn new(held: Vec<usize>) -> Option<Split> {
        Some(Split { cells: NonZeroUsize::new(held.len())?, held })
    }

    #[cfg(test)]
    pub(crate) fn held(&self) -> &[usize] {
        &self.held
    }

    /// The connections over every cell.
    pub fn conns(&self) -> usize {
        self.held.iter().sum()
    }

    /// The first cell that holds other than its share of the split's
    /// connections; `None` when every cell holds its share.
    pub fn uneven(&self) -> Option<Uneven> {
        let shares = shares(self.conns(), self.cells);
        self.held
            .iter()
            .zip(shares)
            .enumerate()
            .find(|(_, (held, share))| **held != *share)
            .map(|(cell, (&held, share))| Uneven { cell, held, share })
    }
}

/// `32/32`: each cell's connections, by cell id.
impl fmt::Display for Split {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let held: Vec<String> = self.held.iter().map(usize::to_string).collect();
        f.write_str(&held.join("/"))
    }
}

/// A cell holding other than its share of a leg's connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Uneven {
    pub cell: usize,
    pub held: usize,
    pub share: usize,
}

impl fmt::Display for Uneven {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cell {} holds {} connections, its share is {}", self.cell, self.held, self.share)
    }
}

/// Why a leg's connections were not placed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SplitError {
    /// A connect or its `INFO server` exchange failed.
    Connect(String),
    /// The reply carries no such field, or not a number.
    MissingField(&'static str),
    /// The node runs another cell count than the leg places over.
    CellCount { node: usize, leg: usize },
    /// The node names a cell past its own count.
    CellOutOfRange { cell: usize, cells: usize },
    /// A connection found no cell under its share within its bound.
    Unbalanced { held: Vec<usize>, shares: Vec<usize>, connects: usize },
}

impl fmt::Display for SplitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SplitError::Connect(why) => write!(f, "a connection to place failed: {why}"),
            SplitError::MissingField(field) => {
                write!(f, "INFO server names no `{field}:` number on a connection")
            }
            SplitError::CellCount { node, leg } => {
                write!(f, "the node runs {node} cells, the leg places over {leg}")
            }
            SplitError::CellOutOfRange { cell, cells } => {
                write!(f, "INFO server names cell {cell} of a node of {cells} cells")
            }
            SplitError::Unbalanced { held, shares, connects } => write!(
                f,
                "unbalanced: no cell under its share within {} connects a connection \
                 (held {held:?}, shares {shares:?}, {connects} connects in all)",
                connects_per_connection_max(held.len())
            ),
        }
    }
}

/// [`CONNECTS_PER_CELL_MAX`] for a node of `cells` cells.
fn connects_per_connection_max(cells: usize) -> usize {
    CONNECTS_PER_CELL_MAX.saturating_mul(cells)
}

/// A placed leg's connections, in connection order, and their split.
#[derive(Debug)]
pub struct Placed {
    pub streams: Vec<TcpStream>,
    pub split: Split,
}

/// Connects `conns` connections to `host:port` one at a time, placed as
/// `split` says. A connection the admission rule refuses is closed before
/// the next connect; one that finds no cell under its share within its
/// bound fails the leg, with every connection made so far closed.
pub fn connect_split(
    host: &str,
    port: u16,
    conns: usize,
    split: CellSplit,
) -> Result<Placed, SplitError> {
    let shares = shares(conns, split.cells);
    let bound = connects_per_connection_max(split.cells.get());
    let mut held = vec![0; split.cells.get()];
    let mut streams = Vec::with_capacity(conns);
    let mut connects = 0;
    while streams.len() < conns {
        let mut tries = 0;
        let (stream, cell) = loop {
            if tries == bound {
                return Err(SplitError::Unbalanced { held, shares, connects });
            }
            tries += 1;
            connects += 1;
            let (stream, cell) = connect_on_cell(host, port, split.cells)?;
            let kept = match split.placement {
                Placement::Balance => admits(&held, &shares, cell),
                Placement::Observe => true,
            };
            if kept {
                break (stream, cell);
            }
        };
        held[cell] += 1;
        streams.push(stream);
    }
    Ok(Placed { streams, split: Split { cells: split.cells, held } })
}

/// One connection and the cell its `INFO server` says serves it.
fn connect_on_cell(
    host: &str,
    port: u16,
    cells: NonZeroUsize,
) -> Result<(TcpStream, usize), SplitError> {
    let mut stream = connect(host, port).map_err(SplitError::Connect)?;
    let reply = request_bounded(&mut stream, &[b"INFO", b"server"], INFO_REPLY_BYTES_MAX)
        .map_err(SplitError::Connect)?;
    let info = parse_info(&reply);
    let number = |field: &'static str| {
        info.get(field)
            .and_then(|value| value.parse::<usize>().ok())
            .ok_or(SplitError::MissingField(field))
    };
    let node = number("cells")?;
    if node != cells.get() {
        return Err(SplitError::CellCount { node, leg: cells.get() });
    }
    let cell = number("cell")?;
    if cell >= node {
        return Err(SplitError::CellOutOfRange { cell, cells: node });
    }
    Ok((stream, cell))
}

/// A node of `cells` cells on a loopback port: it answers each
/// connection's first command, whatever it is, with an `INFO server` body
/// naming the cell `draw` gives that connection's accept index, and holds
/// every connection open. The kernel's draw, scripted.
#[cfg(test)]
pub(crate) fn scripted_node(cells: usize, draw: fn(usize) -> usize) -> u16 {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let port = listener.local_addr().expect("the bound port").port();
    // Detached: it waits in `accept` until the test process ends.
    std::thread::spawn(move || {
        let mut open = Vec::new();
        for (index, stream) in listener.incoming().enumerate() {
            let Ok(mut stream) = stream else { return };
            let mut request = Vec::new();
            let mut chunk = [0u8; 256];
            while crate::resp::reply_len(&request).is_none() {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => request.extend_from_slice(&chunk[..count]),
                }
            }
            let body = format!("# Server\r\ncell:{}\r\ncells:{cells}\r\n", draw(index));
            let reply = format!("${}\r\n{body}\r\n", body.len());
            if stream.write_all(reply.as_bytes()).is_ok() {
                open.push(stream);
            }
        }
    });
    port
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(count: usize) -> NonZeroUsize {
        NonZeroUsize::new(count).expect("a test's cell count is at least 1")
    }

    fn place(node: u16, conns: usize, count: usize, placement: Placement) -> Placed {
        let split = CellSplit { cells: cells(count), placement };
        connect_split("127.0.0.1", node, conns, split).expect("the scripted node places")
    }

    /// One cell holds every connection; two and four split them evenly,
    /// and a remainder falls one a cell on the lowest cells.
    #[test]
    fn each_cell_holds_conns_over_cells_and_the_remainder_falls_low() {
        assert_eq!(shares(64, cells(1)), [64]);
        assert_eq!(shares(64, cells(2)), [32, 32]);
        assert_eq!(shares(64, cells(4)), [16, 16, 16, 16]);
        assert_eq!(shares(512, cells(4)), [128, 128, 128, 128]);
        assert_eq!(shares(10, cells(4)), [3, 3, 2, 2]);
        assert_eq!(shares(3, cells(4)), [1, 1, 1, 0]);
        assert_eq!(shares(0, cells(2)), [0, 0]);
        for conns in 0..40 {
            for count in 1..9 {
                let shares = shares(conns, cells(count));
                assert_eq!(shares.iter().sum::<usize>(), conns);
                assert!(shares.windows(2).all(|pair| pair[0] >= pair[1]));
                assert!(shares[0] - shares[count - 1] <= 1);
            }
        }
    }

    #[test]
    fn a_connection_is_kept_while_its_cell_is_under_its_share() {
        let shares = [2, 1];
        assert!(admits(&[0, 0], &shares, 0));
        assert!(admits(&[1, 0], &shares, 0));
        assert!(!admits(&[2, 0], &shares, 0), "at its share the cell refuses");
        assert!(admits(&[2, 0], &shares, 1));
        assert!(!admits(&[2, 1], &shares, 1));
        assert!(!admits(&[0, 0], &[0, 1], 0), "a cell of no share refuses its first");
    }

    /// Three of every four connects land on cell 0: balancing closes the
    /// surplus and connects again until cell 1 holds its share; observing
    /// keeps the skew, and the rule reads it uneven.
    #[test]
    fn a_skewed_draw_is_balanced_or_observed() {
        let skewed = |index: usize| usize::from(index.is_multiple_of(4));
        let balanced = place(scripted_node(2, skewed), 8, 2, Placement::Balance);
        assert_eq!(balanced.split.held(), [4, 4]);
        assert_eq!(balanced.streams.len(), 8);
        assert_eq!(balanced.split.uneven(), None);
        assert_eq!(balanced.split.to_string(), "4/4");
        let observed = place(scripted_node(2, skewed), 8, 2, Placement::Observe);
        assert_eq!(observed.split.held(), [6, 2]);
        assert_eq!(observed.streams.len(), 8);
        let uneven = observed.split.uneven().expect("6/2 is uneven");
        assert_eq!(uneven, Uneven { cell: 0, held: 6, share: 4 });
        assert_eq!(uneven.to_string(), "cell 0 holds 6 connections, its share is 4");
    }

    /// One cell, four cells round the draw, and a remainder: the split
    /// lands on the shares whichever cells the draw favours first.
    #[test]
    fn balancing_reaches_the_shares_at_one_and_four_cells() {
        let one = place(scripted_node(1, |_| 0), 3, 1, Placement::Balance);
        assert_eq!(one.split.held(), [3]);
        let round = place(scripted_node(4, |index| index % 4), 10, 4, Placement::Balance);
        assert_eq!(round.split.held(), [3, 3, 2, 2]);
        let high_first = place(scripted_node(4, |index| 3 - index % 4), 10, 4, Placement::Balance);
        assert_eq!(high_first.split.held(), [3, 3, 2, 2]);
        assert_eq!(high_first.split.uneven(), None);
    }

    /// A node that puts every connection on one cell never balances: the
    /// leg fails typed after its bound, never hangs.
    #[test]
    fn a_leg_that_cannot_balance_fails_after_its_bound() {
        let split = CellSplit { cells: cells(2), placement: Placement::Balance };
        let failed = connect_split("127.0.0.1", scripted_node(2, |_| 0), 2, split);
        let bound = connects_per_connection_max(2);
        assert_eq!(
            failed.expect_err("cell 1 is never drawn"),
            SplitError::Unbalanced { held: vec![1, 0], shares: vec![1, 1], connects: 1 + bound }
        );
    }

    #[test]
    fn a_node_of_another_shape_is_refused() {
        let split = CellSplit { cells: cells(4), placement: Placement::Observe };
        let failed = connect_split("127.0.0.1", scripted_node(2, |_| 0), 1, split);
        assert_eq!(failed.expect_err("2 cells"), SplitError::CellCount { node: 2, leg: 4 });
        let split = CellSplit { cells: cells(2), placement: Placement::Observe };
        let failed = connect_split("127.0.0.1", scripted_node(2, |_| 5), 1, split);
        assert_eq!(failed.expect_err("cell 5"), SplitError::CellOutOfRange { cell: 5, cells: 2 });
    }
}
