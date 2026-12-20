//! Bounded shortest-path parsing for qualities 10 and 11. Edges are complete
//! Brotli commands, not isolated matches: an edge pays for the insert run,
//! copy, and any explicit distance. Each endpoint keeps its cheapest path
//! and that path's recent distances. This prunes alternatives with different
//! caches, so the result is a candidate, not a guarantee of optimality.

mod discovery;

use super::EncoderConfig;
use super::command::{ExplicitCommand, InsertEncoding};
use super::distance::{DistanceCode, RecentDistances};
use super::hash_tree::TreeMatch;
use super::match_finder::{MatchCommand, Parse};
use super::match_length;
use discovery::{Discovery, MatchCache};

// Bound the predecessor graph independently of WBITS and the metablock size.
const HORIZON: usize = 1 << 18;
const BIT: i64 = 256;
const LENGTH_BITS: u32 = 18;
const LENGTH_MASK: u64 = (1 << LENGTH_BITS) - 1;
const LENGTH_CODE_BITS: u32 = 5;
// Longest local match (tree, dictionary, or recent probe) before the short
// scan's rare long match path. Literal prefix costs stay in a ring covering
// this lookahead rather than a full-horizon array.
const LITERAL_LOOKAHEAD: usize = 128;
const LITERAL_RING: usize = 256;
const LITERAL_RING_MASK: usize = LITERAL_RING - 1;
const DISTANCE_CODE_BITS: u32 = 25;
const PREVIOUS_BITS: u32 = 18;
const PREVIOUS_MASK: u64 = (1 << PREVIOUS_BITS) - 1;
const RECENT_BITS: u32 = 24;
const RECENT_MASK: u32 = (1 << RECENT_BITS) - 1;

static ANALYTIC_COMMAND_PRICES: std::sync::OnceLock<[i64; 704]> = std::sync::OnceLock::new();

fn analytic_command_prices() -> &'static [i64; 704] {
    ANALYTIC_COMMAND_PRICES.get_or_init(|| {
        std::array::from_fn(|symbol| ((11.0 + symbol as f64).log2() * BIT as f64).round() as i64)
    })
}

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

    /// Smoothes greedy command-frequency prices toward the upstream analytic
    /// prior, which helps when greedy commands poorly predict the optimal parse.
    pub(super) fn blend_command_prices(&mut self) {
        let analytic = analytic_command_prices();
        for (cost, prior) in self.commands.iter_mut().zip(analytic.iter()) {
            *cost = (*cost * 40 + *prior * 60) / 100;
        }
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
        let cmd = ExplicitCommand::for_tail(length);
        self.commands[usize::from(cmd.symbol)] + BIT * i64::from(cmd.extra_bit_count())
    }
}

#[derive(Clone, Copy)]
struct Node {
    // Cost relative to encoding the prefix as literals. An insert advances
    // both costs equally, so the best starting points survive long gaps.
    cost: i64,
    // Low 18 bits: previous endpoint in this horizon; bit 18: dictionary
    // copy flag; remaining bits: code/length/length-code union.
    meta: u64,
    // Four recent distances packed as 24-bit values.
    recent: [u32; 3],
}

impl Node {
    const EMPTY: Self = Self {
        cost: i64::MAX,
        meta: 0,
        recent: [0; 3],
    };

    #[inline(always)]
    fn new_lz_packed(
        cost: i64,
        previous: u32,
        distance_code: u32,
        length: usize,
        recent: [u32; 3],
    ) -> Self {
        debug_assert!(previous < 1 << PREVIOUS_BITS);
        debug_assert!((2..=(1 << LENGTH_BITS) + 1).contains(&length));
        debug_assert!(distance_code < 1 << 24);
        let payload = u64::from(distance_code) | (((length - 2) as u64) << 24);
        let meta = u64::from(previous) | (payload << 19);
        Self { cost, meta, recent }
    }

    #[inline(always)]
    fn new_dictionary_packed(
        cost: i64,
        previous: u32,
        distance_code: u32,
        length: usize,
        length_code: usize,
        recent: [u32; 3],
    ) -> Self {
        debug_assert!(previous < 1 << PREVIOUS_BITS);
        debug_assert!(distance_code < 1 << DISTANCE_CODE_BITS);
        debug_assert!((4..=37).contains(&length));
        debug_assert!((4..=24).contains(&length_code));
        let payload = u64::from(distance_code)
            | (((length - 4) as u64) << 25)
            | (((length_code - 4) as u64) << 31);
        debug_assert!(payload < 1 << 42);
        let meta = u64::from(previous) | (1 << PREVIOUS_BITS) | (payload << 19);
        Self { cost, meta, recent }
    }

    #[inline(always)]
    fn previous(self) -> u32 {
        (self.meta & PREVIOUS_MASK) as u32
    }

    #[inline(always)]
    fn is_dictionary(self) -> bool {
        (self.meta >> PREVIOUS_BITS) & 1 != 0
    }

    #[inline(always)]
    fn distance_code(self) -> u32 {
        let payload = self.meta >> 19;
        if self.is_dictionary() {
            (payload & ((1 << DISTANCE_CODE_BITS) - 1)) as u32
        } else {
            (payload & ((1 << 24) - 1)) as u32
        }
    }

    #[inline(always)]
    fn copy_length(self) -> usize {
        let payload = self.meta >> 19;
        if self.is_dictionary() {
            (((payload >> 25) & 0x3f) as usize) + 4
        } else {
            (((payload >> 24) & LENGTH_MASK) as usize) + 2
        }
    }

    #[inline(always)]
    fn length_code(self) -> usize {
        let payload = self.meta >> 19;
        if self.is_dictionary() {
            (((payload >> 31) & 0x1f) as usize) + 4
        } else {
            0
        }
    }

    #[inline(always)]
    fn recent(self) -> [u32; 4] {
        unpack_recent(self.recent)
    }
}

#[inline(always)]
fn pack_recent(recent: [u32; 4]) -> [u32; 3] {
    debug_assert!(recent.iter().all(|&distance| distance <= RECENT_MASK));
    [
        recent[0] | (recent[1] << RECENT_BITS),
        (recent[1] >> (32 - RECENT_BITS)) | (recent[2] << (2 * RECENT_BITS - 32)),
        (recent[2] >> (2 * 32 - 2 * RECENT_BITS)) | (recent[3] << (3 * RECENT_BITS - 64)),
    ]
}

#[inline(always)]
fn unpack_recent(words: [u32; 3]) -> [u32; 4] {
    [
        words[0] & RECENT_MASK,
        (words[0] >> RECENT_BITS) | ((words[1] & 0xffff) << (32 - RECENT_BITS)),
        (words[1] >> (2 * RECENT_BITS - 32)) | ((words[2] & 0xff) << (64 - 2 * RECENT_BITS)),
        words[2] >> (3 * RECENT_BITS - 64),
    ]
}

#[inline(always)]
fn push_recent(words: [u32; 3], distance: u32) -> [u32; 3] {
    debug_assert!(distance <= RECENT_MASK);
    [
        distance | ((words[0] & 0xff) << 24),
        ((words[0] >> 8) & 0xffff) | (((words[0] >> 24) | ((words[1] & 0xff) << 8)) << 16),
        ((words[1] >> 8) & 0xff) | (((words[1] >> 16) | ((words[2] & 0xff) << 16)) << 8),
    ]
}

const SHORT_COPY_LIMIT: usize = 64;
const EXPLICIT_ROWS: usize = crate::lengths::INSERT_BASE.len();
const IMPLICIT_ROWS: usize = 8;

// For lengths through 64 the copy code is always below 16. The first
// eight insert codes can therefore omit the distance for the entire row.
// Prices depend on the current pass, not on the path to a match.
const _: () = assert!(SHORT_COPY_LIMIT < crate::lengths::COPY_BASE[16]);
type CopyPrices = [[i64; SHORT_COPY_LIMIT + 1]; EXPLICIT_ROWS + IMPLICIT_ROWS];

fn copy_prices(commands: &[i64]) -> CopyPrices {
    std::array::from_fn(|row| {
        let insert = InsertEncoding::new(crate::lengths::INSERT_BASE[row % EXPLICIT_ROWS]);
        let mut prices = [0; SHORT_COPY_LIMIT + 1];
        for (length, price) in prices.iter_mut().enumerate().skip(2) {
            let (symbol, extra) = insert.command(length, row >= EXPLICIT_ROWS);
            *price = commands[usize::from(symbol)] + BIT * i64::from(extra);
        }
        prices
    })
}

struct Search<'a> {
    config: EncoderConfig,
    costs: &'a Costs,
    copy_prices: CopyPrices,
    input: &'a [u8],
    base: usize,
    length: usize,
    nodes: Vec<Node>,
    literal_prefix: [i64; LITERAL_RING],
    literal_computed: usize,
    literal_cost: i64,
}

impl Search<'_> {
    fn reset(&mut self, base: usize, length: usize, recent: [usize; 4]) {
        self.base = base;
        self.length = length;
        self.nodes.clear();
        self.nodes.resize(length + 1, Node::EMPTY);
        self.nodes[0] = Node {
            cost: 0,
            meta: 0,
            recent: pack_recent(recent.map(|d| d as u32)),
        };
        self.literal_prefix = [0; LITERAL_RING];
        self.literal_computed = 0;
        self.literal_cost = 0;
    }

    #[inline(always)]
    fn literal_price(&self, index: usize) -> i64 {
        let position = self.base + index;
        let tree = self.costs.contexts.as_ref().map_or(0, |map| {
            usize::from(
                map[super::literal_context_id(self.input, position, self.costs.context_mode)],
            )
        });
        self.costs.literals[tree * 256 + usize::from(self.input[position])]
    }

    fn ensure_literal_prefix(&mut self, end: usize) {
        let end = end.min(self.length);
        if self.literal_computed >= end {
            return;
        }
        let input = self.input;
        let base = self.base;
        let costs = self.costs;
        let ring = &mut self.literal_prefix;
        let mut cost = self.literal_cost;
        let mut computed = self.literal_computed;
        while computed < end {
            let position = base + computed;
            let tree = costs.contexts.as_ref().map_or(0, |map| {
                usize::from(map[super::literal_context_id(input, position, costs.context_mode)])
            });
            cost += costs.literals[tree * 256 + usize::from(input[position])];
            computed += 1;
            ring[computed & LITERAL_RING_MASK] = cost;
        }
        self.literal_computed = computed;
        self.literal_cost = cost;
    }

    #[inline(always)]
    fn literal_prefix_at(&self, index: usize) -> i64 {
        debug_assert!(index <= self.literal_computed);
        debug_assert!(self.literal_computed - index < LITERAL_RING);
        self.literal_prefix[index & LITERAL_RING_MASK]
    }

    #[inline(always)]
    fn literal_delta(&self, start: usize, end: usize) -> i64 {
        if end <= self.literal_computed {
            return self.literal_prefix_at(end) - self.literal_prefix_at(start);
        }
        // Only the short-match scan can produce a match beyond the local
        // lookahead, and its caller then advances past the whole match.
        let mut cost = self.literal_prefix_at(self.literal_computed);
        for index in self.literal_computed..end {
            cost += self.literal_price(index);
        }
        cost - self.literal_prefix_at(start)
    }

    #[inline(always)]
    fn consider(
        &mut self,
        start: usize,
        insert: InsertEncoding,
        pos: usize,
        candidate: TreeMatch,
        code: usize,
    ) {
        let end = pos + candidate.length;
        debug_assert!(
            (2..=1 << LENGTH_BITS).contains(&candidate.length)
                && candidate.length_code < 1 << LENGTH_CODE_BITS
                && code < 1 << DISTANCE_CODE_BITS
        );
        let copy_code = candidate.effective_length_code();
        let (symbol, extra_bits) = insert.command(copy_code, code == 0);
        let mut cost = self.nodes[start].cost
            + self.costs.commands[usize::from(symbol)]
            + BIT * i64::from(extra_bits)
            - self.literal_delta(pos, end);
        if symbol >= 128 {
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
            recent = push_recent(recent, candidate.distance as u32);
        }
        debug_assert_eq!(
            if code >= 16 {
                code - 15
            } else {
                (recent[0] & RECENT_MASK) as usize
            },
            candidate.distance
        );
        self.nodes[end] = if candidate.length_code == 0 {
            Node::new_lz_packed(cost, start as u32, code as u32, candidate.length, recent)
        } else {
            Node::new_dictionary_packed(
                cost,
                start as u32,
                code as u32,
                candidate.length,
                candidate.length_code,
                recent,
            )
        };
    }

    #[inline(always)]
    fn consider_lengths(
        &mut self,
        start: usize,
        insert: InsertEncoding,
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
        let base_literal = self.literal_prefix_at(pos);
        let mut recent = start_node.recent;
        if code != 0 {
            recent = push_recent(recent, distance as u32);
        }
        let dist = DistanceCode::for_code(
            code,
            self.config.direct_distance_codes(),
            self.config.distance_postfix_bits(),
        );
        let distance_cost = self.costs.distances[usize::from(dist.symbol)]
            + BIT * i64::from(dist.extra_bit_count());
        let implicit = code == 0 && insert.code() < IMPLICIT_ROWS;
        let row = insert.code() + if implicit { EXPLICIT_ROWS } else { 0 };
        let prices = &self.copy_prices[row];
        let base = base_cost + base_literal + if implicit { 0 } else { distance_cost };
        #[expect(
            clippy::needless_range_loop,
            reason = "indexing both prices and nodes is faster on ARM64 and x86-64"
        )]
        for length in min_length..=max_length {
            let end = pos + length;
            let cost = base + prices[length] - self.literal_prefix_at(end);
            if cost >= self.nodes[end].cost {
                continue;
            }
            debug_assert_eq!(
                if code >= 16 {
                    code - 15
                } else {
                    (recent[0] & RECENT_MASK) as usize
                },
                distance
            );
            self.nodes[end] = Node::new_lz_packed(cost, start as u32, code as u32, length, recent);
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
        let recent = self.nodes[end].recent().map(|d| d as usize);
        while end != 0 {
            let node = self.nodes[end];
            let from = node.previous() as usize;
            let insert_start = if from == 0 {
                result.tail_start
            } else {
                base + from
            };
            let copy_length = node.copy_length();
            let length_code = node.length_code();
            let position = base + end - copy_length;
            let distance_code = node.distance_code();
            result.commands.push(MatchCommand {
                insert_start: insert_start as u32,
                insert_length: (position - insert_start) as u32,
                copy_length_code: if length_code == 0 {
                    copy_length as u32
                } else {
                    length_code as u32
                },
                distance_code,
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
    Small,
}

pub(super) fn parse(
    input: &[u8],
    start: usize,
    config: EncoderConfig,
    initial: [usize; 4],
    costs: &Costs,
    pass: Pass,
    cache: &mut Option<MatchCache>,
) -> (Parse, [usize; 4]) {
    let window = config.max_backward_distance();
    let mut discovery = Discovery::new(input, start, config, pass, cache);
    let mut result = Parse {
        commands: Vec::new(),
        tail_start: start,
    };
    let mut recent = initial;
    let mut search = Search {
        config,
        costs,
        copy_prices: copy_prices(&costs.commands),
        nodes: Vec::new(),
        input,
        base: 0,
        length: 0,
        literal_prefix: [0; LITERAL_RING],
        literal_computed: 0,
        literal_cost: 0,
    };
    let (width, probes_primary, probes_other) = match pass {
        Pass::Initial => (2, 2, 2),
        Pass::Refine => (4, 16, 4),
        Pass::Small => (2, 16, 2),
    };
    let mut frontier = [0_usize; 4];

    for base in (start..input.len()).step_by(HORIZON) {
        let length = (input.len() - base).min(HORIZON);
        search.reset(base, length, recent);
        let pending = base - result.tail_start;
        let mut frontier_len = 0_usize;
        let mut pos = 0;
        while pos + 2 <= length {
            let cost = search.nodes[pos].cost;
            if cost != i64::MAX {
                let index =
                    frontier[..frontier_len].partition_point(|&i| search.nodes[i].cost < cost);
                if index < width {
                    let new_len = (frontier_len + 1).min(width);
                    for slot in (index + 1..new_len).rev() {
                        frontier[slot] = frontier[slot - 1];
                    }
                    frontier[index] = pos;
                    frontier_len = new_len;
                }
            }
            let absolute = base + pos;
            let backward = absolute.min(window);
            let limit = length - pos;
            search.ensure_literal_prefix(pos + LITERAL_LOOKAHEAD);
            let matches = discovery.find(input, absolute, limit, backward, config.max_distance());
            for &from in &frontier[..frontier_len] {
                let insert = pos - from + if from == 0 { pending } else { 0 };
                let insert_encoding = InsertEncoding::new(insert);
                let mut cache = RecentDistances::default();
                cache.restore(search.nodes[from].recent().map(|d| d as usize));
                // Short codes can make a closer, shorter match cheaper than
                // any of the length records returned by the binary tree.
                // Spend the wider pass's extra probes on the cheapest path:
                // RFC short codes 4..15 adjust either of the last two distances.
                let recent = cache.values();
                let offsets = recent[..2].iter().flat_map(|&base| {
                    [-1, 1, -2, 2, -3, 3].map(|delta| base.wrapping_add_signed(delta))
                });
                let probes = if from == frontier[0] {
                    probes_primary
                } else {
                    probes_other
                };
                for distance in recent.into_iter().chain(offsets).take(probes) {
                    if distance == 0
                        || distance > backward
                        || input[absolute - distance..absolute - distance + 2]
                            != input[absolute..absolute + 2]
                    {
                        continue;
                    }
                    let len = match_length(input, absolute - distance, absolute, limit.min(128));
                    if len >= 2 {
                        search.consider(
                            from,
                            insert_encoding,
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
                    if m.length_code == 0 && m.length <= SHORT_COPY_LIMIT {
                        search.consider_lengths(from, insert_encoding, pos, m, code, min_length);
                    } else {
                        search.consider(from, insert_encoding, pos, m, code);
                    }
                    min_length = m.length + 1;
                }
            }
            let longest = matches.last().map_or(0, |m| m.length);
            let advance = discovery.advance(input, absolute, longest, window);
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
    fn short_copy_rows_match_wire_prices() {
        let commands: [i64; 704] = std::array::from_fn(|i| (i * 31) as i64);
        let prices = copy_prices(&commands);
        for length in crate::lengths::INSERT_BASE {
            let insert = InsertEncoding::new(length);
            for last in [false, true] {
                let implicit = last && insert.code() < IMPLICIT_ROWS;
                let row = insert.code() + if implicit { EXPLICIT_ROWS } else { 0 };
                for (len, &price) in prices[row].iter().enumerate().skip(2) {
                    let (symbol, bits) = insert.command(len, last);
                    assert_eq!(symbol < 128, implicit);
                    assert_eq!(price, commands[usize::from(symbol)] + BIT * i64::from(bits));
                }
            }
        }
    }

    #[test]
    fn node_packing_roundtrips_lz_and_dictionary_fields() {
        assert_eq!(std::mem::size_of::<Node>(), 32);
        let recent = [0x00ff_fff0, 12_345, 4, 16];
        let packed = pack_recent(recent);
        let cases = [
            (
                Node::new_lz_packed(-123_456_789, 262_143, 0x00ff_ffff, 262_144, packed),
                false,
                -123_456_789,
                262_143,
                0x00ff_ffff,
                262_144,
                0,
            ),
            (
                Node::new_lz_packed(42, 123, 9, 3, packed),
                false,
                42,
                123,
                9,
                3,
                0,
            ),
            (
                Node::new_dictionary_packed(99, 456, 17_025_023, 37, 24, packed),
                true,
                99,
                456,
                17_025_023,
                37,
                24,
            ),
            (
                Node::new_dictionary_packed(-7, 65_535, 16, 4, 4, packed),
                true,
                -7,
                65_535,
                16,
                4,
                4,
            ),
        ];
        for (node, dictionary, cost, previous, code, length, length_code) in cases {
            let stored_cost = node.cost;
            assert_eq!(stored_cost, cost);
            assert_eq!(node.previous(), previous);
            assert_eq!(node.is_dictionary(), dictionary);
            assert_eq!(node.distance_code(), code);
            assert_eq!(node.copy_length(), length);
            assert_eq!(node.length_code(), length_code);
            assert_eq!(node.recent(), recent);
        }
    }

    #[test]
    fn packed_recent_push_matches_array_shift() {
        let mut values = [4_u32, 11, 15, 16];
        let mut packed = pack_recent(values);
        for index in 0..256_u32 {
            let distance = 1 + (index * 7919) % RECENT_MASK;
            values.copy_within(..3, 1);
            values[0] = distance;
            packed = push_recent(packed, distance);
            assert_eq!(unpack_recent(packed), values);
        }
        let max = RECENT_MASK;
        let values = [1, max, 0x123456, 0xabcdef];
        assert_eq!(
            unpack_recent(push_recent(pack_recent(values), max)),
            [max, values[0], values[1], values[2]]
        );
    }

    #[test]
    fn literal_cost_ring_matches_direct_sums_across_wraps_and_long_matches() {
        let config = EncoderConfig::new(10, 11, crate::EncoderMode::Generic).unwrap();
        let mut literals = vec![1_usize; 256];
        for (symbol, count) in literals.iter_mut().enumerate() {
            *count = symbol + 1;
        }
        let costs = Costs::new(&literals, &[1; 704], &[1; 64]);
        let input: Vec<u8> = (0..700).map(|index| (index * 37 % 251) as u8).collect();
        let mut search = Search {
            config,
            costs: &costs,
            copy_prices: copy_prices(&costs.commands),
            input: &input,
            base: 0,
            length: input.len(),
            nodes: Vec::new(),
            literal_prefix: [0; LITERAL_RING],
            literal_computed: 0,
            literal_cost: 0,
        };
        search.reset(0, input.len(), [4, 11, 15, 16]);
        let direct = |start: usize, end: usize| -> i64 {
            input[start..end]
                .iter()
                .map(|&byte| costs.literals[usize::from(byte)])
                .sum()
        };
        for start in [0, 1, 127, 128, 129, 200, 255, 256, 500, 690] {
            search.ensure_literal_prefix(start + LITERAL_LOOKAHEAD);
            for length in [0, 1, 2, 3, 37, 64, 128] {
                let end = (start + length).min(input.len());
                assert_eq!(search.literal_delta(start, end), direct(start, end));
            }
            let long_end = (start + 500).min(input.len());
            assert_eq!(
                search.literal_delta(start, long_end),
                direct(start, long_end)
            );
        }
    }

    #[test]
    fn refinement_finds_short_offsets_beyond_the_scan_range() {
        let config = EncoderConfig::new(10, 11, crate::EncoderMode::Generic).unwrap();
        let costs = Costs::new(&[1; 256], &[1; 704], &[1; 64]);
        // Too short for the four-byte tree, too far for the 64-byte scan.
        let mut input = vec![0; 100];
        input[..3].copy_from_slice(b"abc");
        input.extend_from_slice(b"abc");
        for (initial, code) in [([97, 1, 2, 3], 9), ([1, 103, 2, 3], 14)] {
            let (parse, ring) = parse(
                &input,
                100,
                config,
                initial,
                &costs,
                Pass::Refine,
                &mut None,
            );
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
        let (parse, ring) = parse(&input, 0, config, initial, &costs, Pass::Refine, &mut None);
        let mut cache = RecentDistances::default();
        let mut end = 0;
        for cmd in &parse.commands {
            let insert_start = cmd.insert_start as usize;
            let insert_length = cmd.insert_length as usize;
            // This fixture contains only backward references, so the wire
            // copy length is also the number of bytes produced.
            let copy_length = cmd.copy_length_code as usize;
            let recent = cache.values();
            let distance = match cmd.distance_code as usize {
                code @ 0..=3 => recent[code],
                code @ 4..=15 => {
                    let delta = [-1, 1, -2, 2, -3, 3][(code - 4) % 6];
                    recent[(code - 4) / 6].checked_add_signed(delta).unwrap()
                }
                code => code - 15,
            };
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
