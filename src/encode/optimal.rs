//! Bounded shortest-path parsing for qualities 10 and 11. Edges are complete
//! Brotli commands, not isolated matches: an edge pays for the insert run,
//! copy, and any explicit distance. Each endpoint keeps its cheapest path
//! and that path's recent distances. This prunes alternatives with different
//! caches, so the result is a candidate, not a guarantee of optimality.

use super::EncoderConfig;
use super::command::{ExplicitCommand, InsertCommand};
use super::distance::{DistanceCode, RecentDistances};
use super::hash_tree::{HashTree, STORE_LOOKAHEAD, TreeMatch};
use super::match_finder::{MatchCommand, Parse};
use super::match_length;

// Bound the predecessor graph independently of WBITS and the metablock size.
const HORIZON: usize = 1 << 18;
const BIT: i64 = 256;
const LENGTH_BITS: u32 = 19;
const LENGTH_MASK: u32 = (1 << LENGTH_BITS) - 1;

pub(super) struct Costs {
    literals: Vec<i64>,
    contexts: Option<[u8; 64]>,
    context_mode: crate::decode::context::LiteralContextMode,
    commands: Vec<i64>,
    distances: Vec<i64>,
}

// A previously unused symbol must still be reachable on the next pass.
fn prices(histogram: &[usize]) -> Vec<i64> {
    let total = histogram.iter().sum::<usize>() as f64 + histogram.len() as f64 * 0.5;
    histogram
        .iter()
        .map(|&n| ((total / (n as f64 + 0.5)).log2().max(1.0) * BIT as f64).round() as i64)
        .collect()
}

impl Costs {
    pub(super) fn set_contexts(
        &mut self,
        map: [u8; 64],
        histograms: &[Vec<usize>],
        mode: crate::decode::context::LiteralContextMode,
    ) {
        self.contexts = Some(map);
        self.context_mode = mode;
        self.literals = histograms.iter().flat_map(|h| prices(h)).collect();
    }

    pub(super) fn new(literals: &[usize], commands: &[usize], distances: &[usize]) -> Self {
        Self {
            contexts: None,
            context_mode: crate::decode::context::LiteralContextMode::Utf8,
            literals: prices(literals),
            commands: prices(commands),
            distances: prices(distances),
        }
    }

    fn tail(&self, length: usize) -> i64 {
        if length == 0 {
            return 0;
        }
        let cmd = InsertCommand::for_length(length);
        self.commands[usize::from(cmd.symbol)] + BIT * i64::from(cmd.extra_bit_count())
    }
}

#[derive(Clone, Copy)]
struct Node {
    // Cost relative to encoding the prefix as literals. An insert advances
    // both costs equally, so the best starting points survive long gaps.
    cost: i64,
    previous: u32,
    distance: u32,
    distance_code: u32,
    // Copy length in the low bits; zero means the copy length is also the
    // length code, otherwise this stores a dictionary length code.
    length_and_code: u32,
    recent: [u32; 4],
}

impl Node {
    const EMPTY: Self = Self {
        cost: i64::MAX,
        previous: 0,
        distance: 0,
        distance_code: 0,
        length_and_code: 0,
        recent: [0; 4],
    };
}

struct Search<'a> {
    config: EncoderConfig,
    costs: &'a Costs,
    nodes: Vec<Node>,
    literal_cost: Vec<i32>,
}

impl Search<'_> {
    fn reset(&mut self, input: &[u8], base: usize, length: usize, recent: [usize; 4]) {
        let bytes = &input[base..base + length];
        self.nodes.clear();
        self.nodes.resize(bytes.len() + 1, Node::EMPTY);
        self.nodes[0] = Node {
            cost: 0,
            recent: recent.map(|d| d as u32),
            ..Node::EMPTY
        };
        self.literal_cost.clear();
        let mut cumulative = 0_i64;
        self.literal_cost.push(0);
        for (i, &byte) in bytes.iter().enumerate() {
            let tree = self.costs.contexts.as_ref().map_or(0, |map| {
                usize::from(
                    map[super::literal_context_id(input, base + i, self.costs.context_mode)],
                )
            });
            cumulative += self.costs.literals[tree * 256 + usize::from(byte)];
            self.literal_cost
                .push(i32::try_from(cumulative).expect("horizon literal cost fits i32"));
        }
    }

    #[inline(always)]
    fn consider(
        &mut self,
        start: usize,
        insert: usize,
        pos: usize,
        candidate: TreeMatch,
        code: usize,
    ) {
        let end = pos + candidate.length;
        debug_assert!(candidate.length < 1 << LENGTH_BITS && candidate.length_code < 1 << 8);
        let copy_code = candidate.effective_length_code();
        let command = ExplicitCommand::for_insert_and_copy_code(insert, copy_code, code == 0);
        let mut cost = self.nodes[start].cost
            + self.costs.commands[usize::from(command.symbol)]
            + BIT * i64::from(command.extra_bit_count())
            - i64::from(self.literal_cost[end] - self.literal_cost[pos]);
        if command.requires_distance() {
            let dist = DistanceCode::for_code(
                code,
                self.config.direct_distance_codes(),
                self.config.distance_postfix_bits(),
            );
            cost += self.costs.distances[usize::from(dist.symbol)]
                + BIT * i64::from(dist.extra_bit_count());
        }
        if cost >= self.nodes[end].cost {
            return;
        }
        let mut recent = self.nodes[start].recent;
        if code != 0 && candidate.length_code == 0 {
            recent.copy_within(..3, 1);
            recent[0] = candidate.distance as u32;
        }
        self.nodes[end] = Node {
            cost,
            previous: start as u32,
            distance: candidate.distance as u32,
            distance_code: code as u32,
            length_and_code: candidate.length as u32
                | (candidate.length_code as u32) << LENGTH_BITS,
            recent,
        };
    }

    #[inline(always)]
    fn consider_lengths(
        &mut self,
        start: usize,
        insert: usize,
        pos: usize,
        candidate: TreeMatch,
        code: usize,
        min_length: usize,
    ) {
        debug_assert_eq!(candidate.length_code, 0);
        let distance = candidate.distance;
        let max_length = candidate.length;
        let start_node = self.nodes[start];
        let base_cost = start_node.cost;
        let base_literal = self.literal_cost[pos];
        let mut recent = start_node.recent;
        if code != 0 {
            recent.copy_within(..3, 1);
            recent[0] = distance as u32;
        }
        let dist = DistanceCode::for_code(
            code,
            self.config.direct_distance_codes(),
            self.config.distance_postfix_bits(),
        );
        let distance_cost = self.costs.distances[usize::from(dist.symbol)]
            + BIT * i64::from(dist.extra_bit_count());
        for length in min_length..=max_length {
            let command = ExplicitCommand::for_insert_and_copy_code(insert, length, code == 0);
            let end = pos + length;
            let mut cost = base_cost
                + self.costs.commands[usize::from(command.symbol)]
                + BIT * i64::from(command.extra_bit_count())
                - i64::from(self.literal_cost[end] - base_literal);
            if command.requires_distance() {
                cost += distance_cost;
            }
            if cost >= self.nodes[end].cost {
                continue;
            }
            self.nodes[end] = Node {
                cost,
                previous: start as u32,
                distance: distance as u32,
                distance_code: code as u32,
                length_and_code: length as u32,
                recent,
            };
        }
    }

    fn trace(&self, result: &mut Parse, base: usize) -> [usize; 4] {
        let length = self.nodes.len() - 1;
        let pending = base - result.tail_start;
        let mut end = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.cost != i64::MAX)
            .min_by_key(|&(i, n)| {
                n.cost
                    + self
                        .costs
                        .tail(length - i + if i == 0 { pending } else { 0 })
            })
            .unwrap()
            .0;
        let first = result.commands.len();
        let tail_start = if end == 0 {
            result.tail_start
        } else {
            base + end
        };
        let recent = self.nodes[end].recent.map(|d| d as usize);
        while end != 0 {
            let node = self.nodes[end];
            let from = node.previous as usize;
            let insert_start = if from == 0 {
                result.tail_start
            } else {
                base + from
            };
            let copy_length = (node.length_and_code & LENGTH_MASK) as usize;
            let length_code = node.length_and_code >> LENGTH_BITS;
            let position = base + end - copy_length;
            let distance = node.distance as usize;
            result.commands.push(MatchCommand {
                insert_start: insert_start as u32,
                insert_length: (position - insert_start) as u32,
                copy_length: copy_length as u32,
                copy_length_code: if length_code == 0 {
                    copy_length as u32
                } else {
                    length_code
                },
                distance: distance as u32,
                distance_code: node.distance_code,
            });
            end = from;
        }
        result.commands[first..].reverse();
        result.tail_start = tail_start;
        recent
    }
}

#[derive(Clone, Copy)]
pub(super) enum Pass {
    Initial,
    Refine,
}

pub(super) fn parse(
    input: &[u8],
    start: usize,
    config: EncoderConfig,
    initial: [usize; 4],
    costs: &Costs,
    pass: Pass,
) -> (Parse, [usize; 4]) {
    let window = config.max_backward_distance();
    let mut tree = HashTree::new(config.window_bits(), input.len());
    let store_end = input.len().saturating_sub(STORE_LOOKAHEAD - 1);
    tree.store_range(
        input,
        start.saturating_sub(window),
        start.min(store_end),
        window,
    );
    let mut result = Parse {
        commands: Vec::new(),
        tail_start: start,
    };
    let mut recent = initial;
    let mut search = Search {
        config,
        costs,
        nodes: Vec::new(),
        literal_cost: Vec::new(),
    };
    let (width, short_scan) = match pass {
        Pass::Initial => (2, 16),
        Pass::Refine => (4, 64),
    };
    let mut frontier = Vec::with_capacity(width + 1);

    for base in (start..input.len()).step_by(HORIZON) {
        let length = (input.len() - base).min(HORIZON);
        search.reset(input, base, length, recent);
        let pending = base - result.tail_start;
        frontier.clear();
        let mut pos = 0;
        while pos + 2 <= length {
            let cost = search.nodes[pos].cost;
            if cost != i64::MAX {
                let index = frontier.partition_point(|&i: &usize| search.nodes[i].cost < cost);
                if index < width {
                    frontier.insert(index, pos);
                    frontier.truncate(width);
                }
            }
            let absolute = base + pos;
            let backward = absolute.min(window);
            let limit = length - pos;
            let matches = tree.find_all_matches(
                input,
                absolute,
                limit,
                backward,
                config.max_distance(),
                short_scan,
            );
            for &from in &frontier {
                let insert = pos - from + if from == 0 { pending } else { 0 };
                let mut cache = RecentDistances::default();
                cache.restore(search.nodes[from].recent.map(|d| d as usize));
                // Short codes can make a closer, shorter match cheaper than
                // any of the length records returned by the binary tree.
                // Spend the wider pass's extra probes on the cheapest path:
                // RFC short codes 4..15 adjust either of the last two distances.
                let recent = cache.values();
                let offsets = recent[..2].iter().flat_map(|&base| {
                    [-1, 1, -2, 2, -3, 3].map(|delta| base.wrapping_add_signed(delta))
                });
                let probes = match pass {
                    Pass::Initial => 2,
                    Pass::Refine if from == frontier[0] => 16,
                    Pass::Refine => 4,
                };
                for distance in recent.into_iter().chain(offsets).take(probes) {
                    if distance == 0
                        || distance > backward
                        || input[absolute - distance] != input[absolute]
                    {
                        continue;
                    }
                    let len = match_length(input, absolute - distance, absolute, limit.min(128));
                    if len >= 2 {
                        search.consider(
                            from,
                            insert,
                            pos,
                            TreeMatch::lz77(distance, len),
                            cache.compute_code(distance, backward),
                        );
                    }
                }
                let mut min_length = 2;
                for &m in matches {
                    let code = cache.compute_code(m.distance, backward);
                    // Only LZ copies can stop early. A dictionary transform
                    // must emit the full transformed word, even at the tail.
                    if m.length_code == 0 && m.length <= 64 {
                        search.consider_lengths(from, insert, pos, m, code, min_length);
                    } else {
                        search.consider(from, insert, pos, m, code);
                    }
                    min_length = m.length + 1;
                }
            }
            // Avoid quadratic comparisons inside long periodic runs.
            let advance = matches
                .last()
                .map_or(1, |m| if m.length >= 128 { m.length } else { 1 });
            if advance > 1 {
                tree.store_range(
                    input,
                    absolute + 1,
                    (absolute + advance).min(store_end),
                    window,
                );
            }
            pos += advance;
        }

        recent = search.trace(&mut result, base);
    }
    (result, recent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refinement_finds_short_offsets_beyond_the_scan_range() {
        let config = EncoderConfig::new(10, 11, crate::EncoderMode::Generic).unwrap();
        let costs = Costs::new(&[1; 256], &[1; 704], &[1; 64]);
        // Too short for the four-byte tree, too far for the 64-byte scan.
        let mut input = vec![0; 100];
        input[..3].copy_from_slice(b"abc");
        input.extend_from_slice(b"abc");
        for (initial, code) in [([97, 1, 2, 3], 9), ([1, 103, 2, 3], 14)] {
            let (parse, ring) = parse(&input, 100, config, initial, &costs, Pass::Refine);
            assert_eq!(parse.commands.len(), 1);
            assert_eq!(parse.commands[0].distance_code, code);
            assert_eq!(parse.tail_start, input.len());
            assert_eq!(ring, [100, initial[0], initial[1], initial[2]]);
        }
    }

    #[test]
    fn pending_literals_and_recent_distances_cross_search_horizons() {
        let config = EncoderConfig::new(10, 11, crate::EncoderMode::Generic).unwrap();
        let costs = Costs::new(&[1; 256], &[1; 704], &[1; 64]);
        let mut input = vec![b'x'; HORIZON - 3];
        input.extend_from_slice(b"abcxyzxyzxyzxyzxyzxyzxyzxyzxyz");
        let initial = RecentDistances::default().values();
        let (parse, ring) = parse(&input, 0, config, initial, &costs, Pass::Refine);
        let mut cache = RecentDistances::default();
        let mut end = 0;
        for cmd in &parse.commands {
            let insert_start = cmd.insert_start as usize;
            let insert_length = cmd.insert_length as usize;
            let copy_length = cmd.copy_length as usize;
            let distance = cmd.distance as usize;
            assert_eq!(insert_start, end);
            let pos = end + insert_length;
            let limit = pos.min(config.max_backward_distance());
            assert!(distance <= limit);
            assert_eq!(
                cmd.distance_code as usize,
                cache.compute_code(distance, limit)
            );
            if cmd.distance_code != 0 {
                cache.push(distance);
            }
            end = pos + copy_length;
            assert_eq!(&input[pos..end], &input[pos - distance..end - distance]);
        }
        assert!(
            parse
                .commands
                .iter()
                .any(|cmd| (cmd.insert_start as usize) < HORIZON
                    && (cmd.insert_start + cmd.insert_length) as usize >= HORIZON)
        );
        assert_eq!(parse.tail_start, end);
        assert_eq!(ring, cache.values());
    }
}
