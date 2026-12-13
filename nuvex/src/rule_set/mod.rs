//! Bounded decoding of sing-box SRS and mihomo MRS rule sets.
//!
//! A file is a disjunction of rules. Each rule keeps the source boolean
//! structure: SRS default items are AND of value-ORs, logical mode 0/1 is
//! AND/OR, and a non-zero invert wraps the rule in NOT. Domain tries expand
//! to exact/suffix leaves under that same rule. Unknown rule types, items,
//! and matcher/IP-set versions are errors.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub mod mrs;
pub mod srs;

const MAX_DECOMPRESSED: usize = 256 * 1024 * 1024;
const MAX_ITEMS: usize = 1_000_000;
const MAX_LOGICAL_DEPTH: usize = 100;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuleSetFormat {
    Srs,
    Mrs,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cidr {
    pub addr: IpAddr,
    pub prefix: u8,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuleExpr {
    And(Vec<RuleExpr>),
    Or(Vec<RuleExpr>),
    Not(Box<RuleExpr>),
    DomainExact(String),
    DomainSuffix(String),
    DomainKeyword(String),
    IpCidr(Cidr),
    Port(u16),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RuleSet {
    rules: Vec<RuleExpr>,
}

impl RuleSet {
    pub fn parse(format: RuleSetFormat, bytes: &[u8]) -> Result<Self, String> {
        match format {
            RuleSetFormat::Srs => srs::parse_srs(bytes),
            RuleSetFormat::Mrs => mrs::parse_mrs(bytes),
        }
    }

    /// A file matches when any of its rules matches. An empty file matches nothing.
    ///
    /// Trailing dots are stripped once, as a borrow. Domain leaves then compare
    /// ASCII case without allocating a lowercased copy of the host.
    pub fn matches(&self, host: &str, ip: Option<IpAddr>, port: u16) -> bool {
        let host = host.trim_end_matches('.');
        self.rules.iter().any(|rule| rule.matches(host, ip, port))
    }

    /// Domain-only view of the full expression. IP and port leaves are false.
    pub fn matches_domain(&self, host: &str) -> bool {
        self.matches(host, None, 0)
    }

    /// IP-only view of the full expression. Domain and port leaves are false.
    pub fn matches_ip(&self, ip: IpAddr) -> bool {
        self.matches("", Some(ip), 0)
    }
}

impl RuleExpr {
    fn matches(&self, host: &str, ip: Option<IpAddr>, port: u16) -> bool {
        match self {
            RuleExpr::And(items) => items.iter().all(|item| item.matches(host, ip, port)),
            RuleExpr::Or(items) => items.iter().any(|item| item.matches(host, ip, port)),
            RuleExpr::Not(inner) => !inner.matches(host, ip, port),
            RuleExpr::DomainExact(domain) => !host.is_empty() && eq_ascii_host(host, domain),
            RuleExpr::DomainSuffix(suffix) => suffix_ascii_host(host, suffix),
            RuleExpr::DomainKeyword(keyword) => {
                !keyword.is_empty() && contains_ascii_host(host, keyword)
            }
            RuleExpr::IpCidr(cidr) => ip.is_some_and(|ip| cidr.contains(ip)),
            RuleExpr::Port(expected) => port == *expected,
        }
    }
}

/// `host` has already had every trailing dot removed. Patterns parsed from
/// SRS/MRS are stored lowercase; only the host byte is folded, matching
/// `str::to_ascii_lowercase` (ASCII `A-Z` only, every other byte unchanged).
fn eq_ascii_host(host: &str, pattern: &str) -> bool {
    host.len() == pattern.len()
        && host
            .bytes()
            .zip(pattern.bytes())
            .all(|(host_byte, pattern_byte)| host_byte.to_ascii_lowercase() == pattern_byte)
}

fn suffix_ascii_host(host: &str, suffix: &str) -> bool {
    if host.is_empty() || suffix.is_empty() || host.len() < suffix.len() {
        return false;
    }
    let (boundary, tail) = if host.len() == suffix.len() {
        (true, host)
    } else {
        let split = host.len() - suffix.len();
        (host.as_bytes()[split - 1] == b'.', &host[split..])
    };
    boundary && eq_ascii_host(tail, suffix)
}

fn contains_ascii_host(host: &str, keyword: &str) -> bool {
    let keyword = keyword.as_bytes();
    !host.is_empty()
        && !keyword.is_empty()
        && host.len() >= keyword.len()
        && host.as_bytes().windows(keyword.len()).any(|window| {
            window
                .iter()
                .zip(keyword)
                .all(|(host_byte, pattern_byte)| host_byte.to_ascii_lowercase() == *pattern_byte)
        })
}

fn fold(kind: fn(Vec<RuleExpr>) -> RuleExpr, mut items: Vec<RuleExpr>) -> RuleExpr {
    match items.len() {
        0 => kind(Vec::new()),
        1 => items.pop().unwrap(),
        _ => kind(items),
    }
}

struct ExprBudget {
    nodes: usize,
    leaves: usize,
    chars: usize,
}

impl ExprBudget {
    fn new() -> Self {
        Self {
            nodes: 0,
            leaves: 0,
            chars: 0,
        }
    }
    fn node(&mut self) -> Result<(), String> {
        self.nodes += 1;
        if self.nodes > MAX_ITEMS {
            Err("rule expression exceeds node limit".into())
        } else {
            Ok(())
        }
    }
    fn leaf(&mut self) -> Result<(), String> {
        self.leaves += 1;
        self.node()
    }
    fn text(&mut self, len: usize) -> Result<(), String> {
        self.chars = self
            .chars
            .checked_add(len)
            .ok_or("rule text length overflow")?;
        if self.chars > MAX_ITEMS {
            Err("rule text exceeds limit".into())
        } else {
            Ok(())
        }
    }
}

impl Cidr {
    fn contains(self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(network), IpAddr::V4(ip)) if self.prefix <= 32 => {
                let shift = 32 - self.prefix;
                u32::from(network) >> shift == u32::from(ip) >> shift
            }
            (IpAddr::V6(network), IpAddr::V6(ip)) if self.prefix <= 128 => {
                let shift = 128 - self.prefix;
                u128::from(network) >> shift == u128::from(ip) >> shift
            }
            _ => false,
        }
    }
}

pub(super) struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    pub(super) fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }
    pub(super) fn varint(&mut self) -> Result<u64, String> {
        let mut value = 0u64;
        for shift in (0..70).step_by(7) {
            let byte = *self.data.get(self.pos).ok_or("truncated varint")?;
            self.pos += 1;
            if shift == 63 && byte > 1 {
                return Err("varint overflow".into());
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Ok(value);
            }
        }
        Err("varint overflow".into())
    }
    pub(super) fn count(&mut self) -> Result<usize, String> {
        cap_count(self.varint()?)
    }
    pub(super) fn fixed_count(&mut self) -> Result<usize, String> {
        cap_count(self.be_u64()?)
    }
    pub(super) fn sized_bytes(&mut self, max_len: usize) -> Result<&'a [u8], String> {
        let n = usize::try_from(self.varint()?).map_err(|_| "length overflows platform")?;
        if n > max_len {
            return Err("length exceeds limit".into());
        }
        self.take(n)
    }
    pub(super) fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.pos.checked_add(n).ok_or("rule-set length overflow")?;
        let value = self
            .data
            .get(self.pos..end)
            .ok_or("truncated rule-set data")?;
        self.pos = end;
        Ok(value)
    }
    pub(super) fn byte(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    pub(super) fn be_u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub(super) fn be_u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub(super) fn string(&mut self) -> Result<String, String> {
        let bytes = self.sized_bytes(4096)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| "rule string is not UTF-8".into())
    }
}

pub(super) fn cap_count(value: u64) -> Result<usize, String> {
    let count = usize::try_from(value).map_err(|_| "count overflows platform")?;
    if count > MAX_ITEMS {
        Err("rule-set count exceeds limit".into())
    } else {
        Ok(count)
    }
}
pub(super) fn max_decompressed() -> usize {
    MAX_DECOMPRESSED
}
pub(super) fn decode_srs(data: &[u8], version: u8) -> Result<RuleSet, String> {
    if version != 5 {
        return Err(format!("unsupported SRS version {version}"));
    }
    let mut cursor = Cursor::new(data);
    let count = cursor.count()?;
    let mut budget = ExprBudget::new();
    let mut rules = Vec::with_capacity(count);
    for _ in 0..count {
        rules.push(read_srs_rule(&mut cursor, &mut budget, 0)?);
    }
    if cursor.remaining() != 0 {
        return Err("trailing SRS data".into());
    }
    Ok(RuleSet { rules })
}

fn read_srs_rule(
    cursor: &mut Cursor<'_>,
    budget: &mut ExprBudget,
    depth: usize,
) -> Result<RuleExpr, String> {
    if depth > MAX_LOGICAL_DEPTH {
        return Err("SRS logical rule nested too deep".into());
    }
    budget.node()?;
    match cursor.byte()? {
        0 => read_srs_default(cursor, budget),
        1 => {
            let mode = cursor.byte()?;
            let combine = match mode {
                0 => RuleExpr::And as fn(Vec<RuleExpr>) -> RuleExpr,
                1 => RuleExpr::Or as fn(Vec<RuleExpr>) -> RuleExpr,
                _ => return Err(format!("unsupported SRS logical mode {mode}")),
            };
            let count = cursor.count()?;
            let mut children = Vec::with_capacity(count);
            for _ in 0..count {
                children.push(read_srs_rule(cursor, budget, depth + 1)?);
            }
            let invert = cursor.byte()?;
            let expr = fold(combine, children);
            Ok(if invert == 0 {
                expr
            } else {
                budget.node()?;
                RuleExpr::Not(Box::new(expr))
            })
        }
        other => Err(format!("unknown SRS rule type {other}")),
    }
}

/// One default rule is the conjunction of its items. Values of one item are
/// a disjunction. Items this evaluator cannot honor are rejected.
fn read_srs_default(cursor: &mut Cursor<'_>, budget: &mut ExprBudget) -> Result<RuleExpr, String> {
    let mut items = Vec::new();
    loop {
        match cursor.byte()? {
            0 => return Err(unsupported_item("query_type")),
            1 => return Err(unsupported_item("network")),
            2 => items.push(read_domain_matcher(cursor, budget)?),
            3 => items.push(read_keywords(cursor, budget)?),
            4 => return Err(unsupported_item("domain_regex")),
            5 => return Err(unsupported_item("source_ip_cidr")),
            6 => items.push(read_destination_cidrs(cursor, budget)?),
            7 => return Err(unsupported_item("source_port")),
            8 => return Err(unsupported_item("source_port_range")),
            9 => items.push(read_ports(cursor, budget)?),
            10 => return Err(unsupported_item("port_range")),
            11 => return Err(unsupported_item("process_name")),
            12 => return Err(unsupported_item("process_path")),
            13 => return Err(unsupported_item("package_name")),
            14 => return Err(unsupported_item("wifi_ssid")),
            15 => return Err(unsupported_item("wifi_bssid")),
            16 => return Err(unsupported_item("adguard_domain")),
            17 => return Err(unsupported_item("process_path_regex")),
            18 => return Err(unsupported_item("network_type")),
            19 => return Err(unsupported_item("network_is_expensive")),
            20 => return Err(unsupported_item("network_is_constrained")),
            21 => return Err(unsupported_item("network_interface_address")),
            22 => return Err(unsupported_item("default_interface_address")),
            23 => return Err(unsupported_item("package_name_regex")),
            0xff => {
                let invert = cursor.byte()?;
                let expr = fold(RuleExpr::And, items);
                return Ok(if invert == 0 {
                    expr
                } else {
                    budget.node()?;
                    RuleExpr::Not(Box::new(expr))
                });
            }
            other => return Err(format!("unknown SRS rule item {other}")),
        }
    }
}

fn unsupported_item(name: &str) -> String {
    format!("unsupported SRS rule item {name}")
}

fn read_keywords(cursor: &mut Cursor<'_>, budget: &mut ExprBudget) -> Result<RuleExpr, String> {
    let values = read_string_slice(cursor)?;
    let mut leaves = Vec::with_capacity(values.len());
    for value in values {
        budget.leaf()?;
        budget.text(value.len())?;
        leaves.push(RuleExpr::DomainKeyword(value.to_ascii_lowercase()));
    }
    Ok(fold(RuleExpr::Or, leaves))
}

fn read_ports(cursor: &mut Cursor<'_>, budget: &mut ExprBudget) -> Result<RuleExpr, String> {
    let count = cursor.count()?;
    let mut leaves = Vec::with_capacity(count);
    for _ in 0..count {
        budget.leaf()?;
        leaves.push(RuleExpr::Port(cursor.be_u16()?));
    }
    Ok(fold(RuleExpr::Or, leaves))
}

fn read_string_slice(cursor: &mut Cursor<'_>) -> Result<Vec<String>, String> {
    let count = cursor.count()?;
    (0..count).map(|_| cursor.string()).collect()
}

fn read_domain_matcher(
    cursor: &mut Cursor<'_>,
    budget: &mut ExprBudget,
) -> Result<RuleExpr, String> {
    let version = cursor.byte()?;
    if version != 0 {
        return Err(format!("unsupported SRS domain matcher version {version}"));
    }
    let leaves = read_u64_slice(cursor)?;
    let bitmap = read_u64_slice(cursor)?;
    let labels = cursor.sized_bytes(MAX_ITEMS)?.to_vec();
    let (ones, zeros) = count_label_bitmap(&bitmap);
    if ones != zeros + 1 || labels.len() != zeros {
        return Err("malformed SRS domain matcher".into());
    }
    let (exact, suffixes) = dump_domains(&leaves, &bitmap, &labels)?;
    let mut exprs = Vec::with_capacity(exact.len() + suffixes.len());
    for domain in exact {
        budget.leaf()?;
        budget.text(domain.len())?;
        exprs.push(RuleExpr::DomainExact(domain));
    }
    for suffix in suffixes {
        budget.leaf()?;
        budget.text(suffix.len())?;
        exprs.push(RuleExpr::DomainSuffix(suffix));
    }
    Ok(fold(RuleExpr::Or, exprs))
}

fn read_u64_slice(cursor: &mut Cursor<'_>) -> Result<Vec<u64>, String> {
    let count = cursor.count()?;
    (0..count).map(|_| cursor.be_u64()).collect()
}

fn count_label_bitmap(words: &[u64]) -> (usize, usize) {
    let mut ones = 0usize;
    let mut last_one = None;
    for (word_index, word) in words.iter().copied().enumerate() {
        ones += word.count_ones() as usize;
        if word != 0 {
            last_one = Some((word_index << 6) + (63 - word.leading_zeros() as usize));
        }
    }
    (ones, last_one.map_or(0, |index| index + 1 - ones))
}

fn bit(words: &[u64], index: usize) -> bool {
    words
        .get(index >> 6)
        .is_some_and(|word| word & (1u64 << (index & 63)) != 0)
}
fn rank_ones(words: &[u64], until: usize) -> usize {
    let full = until >> 6;
    let mut count = words
        .iter()
        .take(full)
        .map(|word| word.count_ones() as usize)
        .sum();
    if let Some(word) = words.get(full) {
        let mask = if until & 63 == 0 {
            0
        } else {
            (1u64 << (until & 63)) - 1
        };
        count += (word & mask).count_ones() as usize;
    }
    count
}
fn select_ith_one(words: &[u64], mut index: usize) -> Option<usize> {
    for (word_index, word) in words.iter().copied().enumerate() {
        let ones = word.count_ones() as usize;
        if index < ones {
            for bit_index in 0..64 {
                if word & (1u64 << bit_index) != 0 {
                    if index == 0 {
                        return Some((word_index << 6) + bit_index);
                    }
                    index -= 1;
                }
            }
        } else {
            index -= ones;
        }
    }
    None
}
fn count_zeros(words: &[u64], until: usize) -> usize {
    until - rank_ones(words, until)
}

fn dump_domains(
    leaves: &[u64],
    bitmap: &[u64],
    labels: &[u8],
) -> Result<(Vec<String>, Vec<String>), String> {
    let mut exact = Vec::new();
    let mut suffixes = Vec::new();
    let mut current = Vec::new();
    let mut stack = vec![(0usize, 0usize)];
    if bit(leaves, 0) {
        exact.push(String::new());
    }
    while let Some((node, bitmap_index)) = stack.pop() {
        if bit(bitmap, bitmap_index) {
            current.pop();
            if let Some(parent) = stack.last_mut() {
                parent.1 += 1;
            }
            continue;
        }
        let label = *labels
            .get(bitmap_index - node)
            .ok_or("malformed SRS label index")?;
        current.push(label);
        let next_node = count_zeros(bitmap, bitmap_index + 1);
        let next_bitmap = select_ith_one(
            bitmap,
            next_node.checked_sub(1).ok_or("malformed SRS node")?,
        )
        .ok_or("malformed SRS select")?
            + 1;
        if bit(leaves, next_node) {
            let key = current.iter().rev().copied().collect::<Vec<_>>();
            let text = String::from_utf8(key).map_err(|_| "SRS domain is not UTF-8")?;
            let text = text.to_ascii_lowercase();
            match text.as_bytes().first().copied() {
                Some(b'\n') => suffixes.push(text[1..].to_owned()),
                Some(b'\r') => {
                    let raw = &text[1..];
                    suffixes.push(raw.trim_start_matches('.').to_owned());
                }
                _ => exact.push(text),
            }
        }
        stack.push((node, bitmap_index));
        stack.push((next_node, next_bitmap));
    }
    exact.sort();
    exact.dedup();
    suffixes.sort();
    suffixes.dedup();
    Ok((exact, suffixes))
}

fn read_destination_cidrs(
    cursor: &mut Cursor<'_>,
    budget: &mut ExprBudget,
) -> Result<RuleExpr, String> {
    let cidrs = read_ip_set(cursor)?;
    let mut leaves = Vec::with_capacity(cidrs.len());
    for cidr in cidrs {
        budget.leaf()?;
        leaves.push(RuleExpr::IpCidr(cidr));
    }
    Ok(fold(RuleExpr::Or, leaves))
}

fn read_ip_set(cursor: &mut Cursor<'_>) -> Result<Vec<Cidr>, String> {
    let version = cursor.byte()?;
    if version != 1 {
        return Err(format!("unsupported SRS IP set version {version}"));
    }
    let count = cursor.fixed_count()?;
    let mut values = Vec::new();
    for _ in 0..count {
        let from = read_ip_address(cursor)?;
        let to = read_ip_address(cursor)?;
        add_ip_range_addrs(&mut values, from, to)?;
    }
    Ok(values)
}
fn read_ip_address(cursor: &mut Cursor<'_>) -> Result<Vec<u8>, String> {
    let size = cursor.count()?;
    if size != 4 && size != 16 {
        return Err("invalid SRS IP address width".into());
    }
    Ok(cursor.take(size)?.to_vec())
}

pub(super) fn decode_mrs(data: &[u8]) -> Result<RuleSet, String> {
    let mut cursor = Cursor::new(data);
    if cursor.take(4)? != b"MRS\x01" {
        return Err("invalid MRS magic".into());
    }
    let behavior = cursor.byte()?;
    let count = cursor.fixed_count()?;
    let extra =
        usize::try_from(cursor.be_u64()?).map_err(|_| "MRS extra length overflows platform")?;
    if extra > MAX_ITEMS {
        return Err("MRS extra data exceeds limit".into());
    }
    // The extra field is an explicit reserved length and carries no predicate.
    cursor.take(extra)?;
    let mut budget = ExprBudget::new();
    let rule = match behavior {
        0 => decode_mrs_domain(&mut cursor, &mut budget, count)?,
        1 => decode_mrs_ip(&mut cursor, &mut budget, count)?,
        other => return Err(format!("unsupported MRS behavior {other}")),
    };
    if cursor.remaining() != 0 {
        return Err("trailing MRS data".into());
    }
    Ok(RuleSet { rules: vec![rule] })
}

fn decode_mrs_domain(
    cursor: &mut Cursor<'_>,
    budget: &mut ExprBudget,
    count: usize,
) -> Result<RuleExpr, String> {
    let version = cursor.byte()?;
    if version != 1 {
        return Err(format!("unsupported MRS domain set version {version}"));
    }
    let leaves = read_fixed_u64_slice(cursor)?;
    let bitmap = read_fixed_u64_slice(cursor)?;
    let label_len = usize::try_from(cursor.be_u64()?).map_err(|_| "MRS label length overflows")?;
    if label_len > MAX_ITEMS {
        return Err("MRS labels exceed limit".into());
    }
    let labels = cursor.take(label_len)?.to_vec();
    let (ones, zeros) = count_label_bitmap(&bitmap);
    if ones != zeros + 1 || labels.len() != zeros {
        return Err("malformed MRS domain set".into());
    }
    let (exact, suffixes) = dump_domains(&leaves, &bitmap, &labels)?;
    // The header count is the source rule count, not a predicate of its own.
    let _ = count;
    let mut exprs = Vec::with_capacity(exact.len() + suffixes.len());
    for domain in exact {
        budget.leaf()?;
        budget.text(domain.len())?;
        exprs.push(RuleExpr::DomainExact(domain));
    }
    for suffix in suffixes {
        budget.leaf()?;
        budget.text(suffix.len())?;
        exprs.push(RuleExpr::DomainSuffix(suffix));
    }
    budget.node()?;
    Ok(fold(RuleExpr::Or, exprs))
}

fn decode_mrs_ip(
    cursor: &mut Cursor<'_>,
    budget: &mut ExprBudget,
    count: usize,
) -> Result<RuleExpr, String> {
    let version = cursor.byte()?;
    if version != 1 {
        return Err(format!("unsupported MRS IP set version {version}"));
    }
    let encoded = cursor.fixed_count()?;
    if encoded != count {
        return Err("MRS IP count mismatch".into());
    }
    let mut leaves = Vec::new();
    for _ in 0..encoded {
        let from = cursor.take(16)?;
        let to = cursor.take(16)?;
        let from = unmap_mrs(from);
        let to = unmap_mrs(to);
        if from.len() != to.len() {
            return Err("MRS IP range mixes address families".into());
        }
        for cidr in add_ip_range_owned(&from, &to)? {
            budget.leaf()?;
            leaves.push(RuleExpr::IpCidr(cidr));
        }
    }
    budget.node()?;
    Ok(fold(RuleExpr::Or, leaves))
}

fn read_fixed_u64_slice(cursor: &mut Cursor<'_>) -> Result<Vec<u64>, String> {
    let count = cursor.fixed_count()?;
    (0..count).map(|_| cursor.be_u64()).collect()
}

fn add_ip_range_addrs(out: &mut Vec<Cidr>, from: Vec<u8>, to: Vec<u8>) -> Result<(), String> {
    out.extend(add_ip_range_owned(&from, &to)?);
    Ok(())
}
fn add_ip_range_owned(from: &[u8], to: &[u8]) -> Result<Vec<Cidr>, String> {
    if from.len() != to.len() || (from.len() != 4 && from.len() != 16) || from > to {
        return Err("invalid IP range".into());
    }
    let mut start = address_to_u128(from);
    let end = address_to_u128(to);
    let bits = (from.len() * 8) as u32;
    let mut out = Vec::new();
    loop {
        let span = if start == 0 {
            bits
        } else {
            start.trailing_zeros().min(bits)
        };
        // `1u128 << 128` panics, and `u128::MAX - start + 1` overflows when
        // `start` is 0. A 128-bit aligned block is the whole space, so it
        // covers `end` exactly when `start` is 0 and `end` is `u128::MAX`.
        let covers_through_end = if span == 128 {
            start == 0 && end == u128::MAX
        } else {
            end - start >= (1u128 << span) - 1
        };
        let size_bits = if start == end {
            0
        } else if covers_through_end {
            span
        } else {
            (end - start + 1).ilog2()
        };
        let prefix = u8::try_from(bits - size_bits).unwrap();
        out.push(make_cidr(from.len(), start, prefix)?);
        if out.len() > MAX_ITEMS {
            return Err("IP range expands beyond limit".into());
        }
        // Stop only when this block includes `end`. An aligned block can be
        // smaller than its alignment (`0.0.0.0/32` has span 32 and size 0) and
        // must still advance. `size_bits == 128` is the whole u128 space, whose
        // length cannot be shifted into a u128.
        if size_bits == 128 || end - start == (1u128 << size_bits) - 1 {
            break;
        }
        start += 1u128 << size_bits;
    }
    Ok(out)
}
fn unmap_mrs(bytes: &[u8]) -> Vec<u8> {
    if bytes.len() == 16 && bytes[..12] == [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff] {
        bytes[12..].to_vec()
    } else {
        bytes.to_vec()
    }
}
fn address_to_u128(bytes: &[u8]) -> u128 {
    let mut value = 0u128;
    for byte in bytes {
        value = (value << 8) | u128::from(*byte);
    }
    value
}
fn make_cidr(width: usize, value: u128, prefix: u8) -> Result<Cidr, String> {
    let bytes = value.to_be_bytes();
    let addr = if width == 4 {
        IpAddr::V4(Ipv4Addr::from(u32::from_be_bytes(
            bytes[12..].try_into().unwrap(),
        )))
    } else {
        IpAddr::V6(Ipv6Addr::from(bytes))
    };
    Ok(Cidr { addr, prefix })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zlib_srs(payload: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(payload).unwrap();
        let mut out = b"SRS\x05".to_vec();
        out.extend(encoder.finish().unwrap());
        out
    }
    fn zstd_mrs(payload: &[u8]) -> Vec<u8> {
        ruzstd::encoding::compress_to_vec(payload, ruzstd::encoding::CompressionLevel::Uncompressed)
    }
    fn parse_srs(payload: &[u8]) -> RuleSet {
        RuleSet::parse(RuleSetFormat::Srs, &zlib_srs(payload)).unwrap()
    }

    fn uvar(value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        let mut rest = value;
        loop {
            let mut byte = (rest & 0x7f) as u8;
            rest >>= 7;
            if rest != 0 {
                byte |= 0x80;
                out.push(byte);
            } else {
                out.push(byte);
                break;
            }
        }
        out
    }
    fn text(value: &str) -> Vec<u8> {
        let mut out = uvar(value.len() as u64);
        out.extend(value.as_bytes());
        out
    }
    fn texts(values: &[&str]) -> Vec<u8> {
        let mut out = uvar(values.len() as u64);
        for value in values {
            out.extend(text(value));
        }
        out
    }
    fn ports(values: &[u16]) -> Vec<u8> {
        let mut out = uvar(values.len() as u64);
        for value in values {
            out.extend(value.to_be_bytes());
        }
        out
    }
    fn ip_set(ranges: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut out = vec![1];
        out.extend((ranges.len() as u64).to_be_bytes());
        for (from, to) in ranges {
            out.extend(uvar(from.len() as u64));
            out.extend(*from);
            out.extend(uvar(to.len() as u64));
            out.extend(*to);
        }
        out
    }

    /// Succinct set of one domain, built the way sing `newSuccinctSet` builds it:
    /// the stored key is rune-reversed and edges are emitted in BFS order.
    fn matcher_key(domain: &[u8]) -> Vec<u8> {
        let key = domain.iter().rev().copied().collect::<Vec<_>>();
        succinct_keys(std::slice::from_ref(&key))
    }
    fn succinct_keys(keys: &[Vec<u8>]) -> Vec<u8> {
        let mut keys = keys.to_vec();
        keys.sort();
        keys.dedup();
        let mut labels = Vec::new();
        let mut bitmap_bits = Vec::new();
        let mut leaf_bits = Vec::new();
        let mut queue = vec![(0usize, keys.len(), 0usize)];
        let mut index = 0usize;
        while index < queue.len() {
            let (mut start, end, col) = queue[index];
            index += 1;
            if col == keys[start].len() {
                start += 1;
                leaf_bits.push(true);
            } else {
                leaf_bits.push(false);
            }
            let mut cursor = start;
            while cursor < end {
                let frm = cursor;
                let ch = keys[frm][col];
                while cursor < end && keys[cursor][col] == ch {
                    cursor += 1;
                }
                queue.push((frm, cursor, col + 1));
                labels.push(ch);
                bitmap_bits.push(false);
            }
            bitmap_bits.push(true);
        }
        let mut out = vec![0];
        out.extend(u64_slice(&bit_words(&leaf_bits)));
        out.extend(u64_slice(&bit_words(&bitmap_bits)));
        out.extend(uvar(labels.len() as u64));
        out.extend(labels);
        out
    }
    fn bit_words(bits: &[bool]) -> Vec<u64> {
        let mut words = vec![0u64; bits.len().div_ceil(64)];
        for (index, bit) in bits.iter().copied().enumerate() {
            if bit {
                words[index >> 6] |= 1u64 << (index & 63);
            }
        }
        words
    }
    fn u64_slice(words: &[u64]) -> Vec<u8> {
        let mut out = uvar(words.len() as u64);
        for word in words {
            out.extend(word.to_be_bytes());
        }
        out
    }
    /// MRS `DomainSet.WriteBin` stores version 1, both bitmaps, and the label
    /// length as big-endian `int64`s. SRS uses version 0 and varint counts, so
    /// an SRS matcher blob is not a valid MRS domain set.
    fn mrs_domain_set(domain: &[u8]) -> Vec<u8> {
        let srs = matcher_key(domain);
        let mut cursor = Cursor::new(&srs);
        let version = cursor.byte().unwrap();
        assert_eq!(version, 0, "SRS domain matcher version");
        let leaves = read_u64_slice(&mut cursor).unwrap();
        let bitmap = read_u64_slice(&mut cursor).unwrap();
        let labels = cursor.sized_bytes(MAX_ITEMS).unwrap().to_vec();
        assert_eq!(cursor.remaining(), 0);
        let mut out = vec![1];
        out.extend(fixed_u64_slice(&leaves));
        out.extend(fixed_u64_slice(&bitmap));
        out.extend((labels.len() as u64).to_be_bytes());
        out.extend(labels);
        out
    }
    fn fixed_u64_slice(words: &[u64]) -> Vec<u8> {
        let mut out = (words.len() as u64).to_be_bytes().to_vec();
        for word in words {
            out.extend(word.to_be_bytes());
        }
        out
    }
    /// Mihomo writes every range endpoint with `netip.Addr.As16`. IPv4 becomes
    /// the mapped form `::ffff:0:0/96`; sixteen zero bytes are IPv6 `::`, not
    /// `0.0.0.0`.
    fn mrs_mapped_v4(octets: [u8; 4]) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[10] = 0xff;
        out[11] = 0xff;
        out[12..].copy_from_slice(&octets);
        out
    }

    fn default_rule(body: &[u8], invert: u8) -> Vec<u8> {
        let mut out = vec![0];
        out.extend(body);
        out.push(0xff);
        out.push(invert);
        out
    }
    fn file_of(rules: &[Vec<u8>]) -> Vec<u8> {
        let mut out = uvar(rules.len() as u64);
        for rule in rules {
            out.extend(rule);
        }
        out
    }

    #[test]
    fn and_domain_and_port_rejects_wrong_port() {
        let mut body = vec![2];
        body.extend(matcher_key(b"example.com"));
        body.push(9);
        body.extend(ports(&[443]));
        let set = parse_srs(&file_of(&[default_rule(&body, 0)]));
        assert!(set.matches("Example.COM.", None, 443));
        assert!(!set.matches("example.com", None, 80));
        assert!(!set.matches("www.example.com", None, 443));
        assert!(!set.matches_domain("example.com"));
    }

    #[test]
    fn not_inverts_the_whole_rule() {
        let mut body = vec![3];
        body.extend(texts(&["ads"]));
        let set = parse_srs(&file_of(&[default_rule(&body, 1)]));
        assert!(!set.matches("Ads.example", None, 1));
        assert!(set.matches("example.com", None, 1));
        assert!(!set.matches("no.ads.net", None, 9));
    }

    #[test]
    fn or_matches_when_any_child_matches() {
        let domain = default_rule(
            &{
                let mut body = vec![2];
                body.extend(matcher_key(b"one.test"));
                body
            },
            0,
        );
        let port = default_rule(
            &{
                let mut body = vec![9];
                body.extend(ports(&[8080]));
                body
            },
            0,
        );
        let mut logical = vec![1, 1, 2];
        logical.extend(domain);
        logical.extend(port);
        logical.push(0);
        let set = parse_srs(&file_of(&[logical]));
        assert!(set.matches("one.test", None, 1));
        assert!(set.matches("other.test", None, 8080));
        assert!(!set.matches("other.test", None, 1));
    }

    #[test]
    fn unknown_item_is_rejected() {
        let mut body = vec![4];
        body.extend(texts(&[r"example\.com"]));
        let err = RuleSet::parse(
            RuleSetFormat::Srs,
            &zlib_srs(&file_of(&[default_rule(&body, 0)])),
        )
        .unwrap_err();
        assert!(err.contains("domain_regex"), "{err}");
    }

    #[test]
    fn truncated_and_trailing_payloads_are_rejected() {
        let truncated = RuleSet::parse(RuleSetFormat::Srs, &zlib_srs(&[0x01])).unwrap_err();
        assert!(truncated.contains("truncated"), "{truncated}");
        let mut extra = file_of(&[default_rule(&[], 0)]);
        extra.push(0);
        let trailing = RuleSet::parse(RuleSetFormat::Srs, &zlib_srs(&extra)).unwrap_err();
        assert!(trailing.contains("trailing"), "{trailing}");
    }

    #[test]
    fn ipv4_and_ipv6_cidr_edges() {
        let v4 = [192u8, 0, 2, 0];
        let v4_end = [192u8, 0, 2, 255];
        let mut v6 = [0u8; 16];
        v6[0] = 0x20;
        v6[1] = 0x01;
        v6[2] = 0x0d;
        v6[3] = 0xb8;
        let mut v6_end = v6;
        v6_end[4] = 0xff;
        for byte in &mut v6_end[5..] {
            *byte = 0xff;
        }
        let mut body = vec![6];
        body.extend(ip_set(&[(&v4, &v4_end), (&v6, &v6_end)]));
        let set = parse_srs(&file_of(&[default_rule(&body, 0)]));
        let inside_v4: IpAddr = "192.0.2.0".parse().unwrap();
        let edge_v4: IpAddr = "192.0.2.255".parse().unwrap();
        let outside_v4: IpAddr = "192.0.3.0".parse().unwrap();
        let inside_v6: IpAddr = "2001:db8::1".parse().unwrap();
        let edge_v6: IpAddr = "2001:db8:ffff:ffff:ffff:ffff:ffff:ffff".parse().unwrap();
        let outside_v6: IpAddr = "2001:db9::".parse().unwrap();
        assert!(set.matches("", Some(inside_v4), 0));
        assert!(set.matches("", Some(edge_v4), 0));
        assert!(!set.matches("", Some(outside_v4), 0));
        assert!(set.matches("", Some(inside_v6), 0));
        assert!(set.matches("", Some(edge_v6), 0));
        assert!(!set.matches("", Some(outside_v6), 0));
        assert!(!set.matches("", None, 0));
        assert!(set.matches_ip(inside_v4));
        assert!(!set.matches_ip(outside_v6));
    }

    #[test]
    fn rules_are_not_merged_across_the_file() {
        let first = default_rule(
            &{
                let mut body = vec![2];
                body.extend(matcher_key(b"a.test"));
                body.push(9);
                body.extend(ports(&[1]));
                body
            },
            0,
        );
        let second = default_rule(
            &{
                let mut body = vec![2];
                body.extend(matcher_key(b"b.test"));
                body.push(9);
                body.extend(ports(&[2]));
                body
            },
            0,
        );
        let set = parse_srs(&file_of(&[first, second]));
        assert!(set.matches("a.test", None, 1));
        assert!(set.matches("b.test", None, 2));
        assert!(!set.matches("a.test", None, 2));
        assert!(!set.matches("b.test", None, 1));
    }

    #[test]
    fn empty_file_matches_nothing() {
        let set = parse_srs(&uvar(0));
        assert!(!set.matches("example.com", Some("192.0.2.1".parse().unwrap()), 443));
    }

    #[test]
    fn suffix_matches_on_a_label_boundary() {
        let mut body = vec![2];
        body.extend(matcher_key(b"\nexample.com"));
        let set = parse_srs(&file_of(&[default_rule(&body, 0)]));
        assert!(set.matches("example.com", None, 0));
        assert!(set.matches("a.example.com.", None, 0));
        assert!(!set.matches("notexample.com", None, 0));
        assert!(!set.matches("example.com.evil", None, 0));
    }

    #[test]
    fn domain_predicates_ignore_ascii_case_and_trailing_dots() {
        let mut exact = vec![2];
        exact.extend(matcher_key(b"Example.COM"));
        let set = parse_srs(&file_of(&[default_rule(&exact, 0)]));
        assert!(set.matches("example.com", None, 0));
        assert!(set.matches("EXAMPLE.COM...", None, 0));
        assert!(!set.matches("example.com.extra", None, 0));
        assert!(!set.matches("...", None, 0));
        assert!(!set.matches("", None, 0));

        let mut suffix = vec![2];
        suffix.extend(matcher_key(b"\nExample.COM"));
        let set = parse_srs(&file_of(&[default_rule(&suffix, 0)]));
        assert!(set.matches("EXAMPLE.com", None, 0));
        assert!(set.matches("A.Example.COM.", None, 0));
        assert!(set.matches("a.example.com...", None, 0));
        assert!(!set.matches("notexample.com", None, 0));
        assert!(!set.matches("example.com.evil", None, 0));
        assert!(!set.matches("", None, 0));
        assert!(!set.matches(".", None, 0));

        let set = parse_srs(&file_of(&[default_rule(&texts_item(&["ADS"]), 0)]));
        assert!(set.matches("no.Ads.NET", None, 0));
        assert!(set.matches("ADS.", None, 0));
        assert!(!set.matches("ad", None, 0));
        assert!(!set.matches("", None, 0));
        assert!(!set.matches("...", None, 0));
        assert!(!set.matches("example.com", None, 0));
    }

    fn texts_item(values: &[&str]) -> Vec<u8> {
        let mut out = vec![3];
        out.extend(texts(values));
        out
    }

    #[test]
    fn mrs_domain_and_ip_behaviors_keep_their_predicates() {
        let mut domain = b"MRS\x01".to_vec();
        domain.push(0);
        domain.extend(1u64.to_be_bytes());
        domain.extend(0u64.to_be_bytes());
        domain.extend(mrs_domain_set(b"example.com"));
        let set = RuleSet::parse(RuleSetFormat::Mrs, &zstd_mrs(&domain)).unwrap();
        assert!(set.matches("example.com", None, 9));
        assert!(!set.matches("example.org", None, 9));

        let mut ip = b"MRS\x01".to_vec();
        ip.push(1);
        ip.extend(1u64.to_be_bytes());
        ip.extend(0u64.to_be_bytes());
        ip.push(1);
        ip.extend(1u64.to_be_bytes());
        let from = mrs_mapped_v4([192, 0, 2, 1]);
        ip.extend(from);
        ip.extend(from);
        let set = RuleSet::parse(RuleSetFormat::Mrs, &zstd_mrs(&ip)).unwrap();
        assert!(set.matches_ip("192.0.2.1".parse().unwrap()));
        assert!(!set.matches_ip("192.0.2.2".parse().unwrap()));
        assert!(!set.matches_domain("192.0.2.1"));
        // Sixteen zero bytes are not the IPv4-mapped prefix, so they stay IPv6.
        let mut bare = b"MRS\x01".to_vec();
        bare.push(1);
        bare.extend(1u64.to_be_bytes());
        bare.extend(0u64.to_be_bytes());
        bare.push(1);
        bare.extend(1u64.to_be_bytes());
        let mut bare_addr = [0u8; 16];
        bare_addr[15] = 1;
        bare.extend(bare_addr);
        bare.extend(bare_addr);
        let set = RuleSet::parse(RuleSetFormat::Mrs, &zstd_mrs(&bare)).unwrap();
        assert!(!set.matches_ip("0.0.0.1".parse().unwrap()));
        assert!(set.matches_ip("::1".parse().unwrap()));
    }

    #[test]
    fn ip_ranges_cover_the_whole_address_space_without_shifting_128() {
        let one = add_ip_range_owned(&[0, 0, 0, 0], &[0, 0, 0, 0]).unwrap();
        assert_eq!(
            one,
            vec![Cidr {
                addr: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                prefix: 32,
            }]
        );
        let all_v4 = add_ip_range_owned(&[0, 0, 0, 0], &[255, 255, 255, 255]).unwrap();
        assert_eq!(
            all_v4,
            vec![Cidr {
                addr: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                prefix: 0,
            }]
        );
        let all_v6 = add_ip_range_owned(&[0u8; 16], &[0xff; 16]).unwrap();
        assert_eq!(
            all_v6,
            vec![Cidr {
                addr: IpAddr::V6(Ipv6Addr::UNSPECIFIED),
                prefix: 0,
            }]
        );
        let top = add_ip_range_owned(&[0xff; 16], &[0xff; 16]).unwrap();
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].prefix, 128);
        assert!(top[0].contains("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff".parse().unwrap()));
        assert!(!top[0].contains("ffff:ffff:ffff:ffff:ffff:ffff:ffff:fffe".parse().unwrap()));
        // The last aligned block of ::/1 ends at the top of the space.
        let mut half = [0u8; 16];
        half[0] = 0x80;
        let upper = add_ip_range_owned(&half, &[0xff; 16]).unwrap();
        assert_eq!(
            upper,
            vec![Cidr {
                addr: "8000::".parse().unwrap(),
                prefix: 1,
            }]
        );
        // 0.0.0.1 through 0.0.0.3 is not one aligned block: /32 then /31.
        let split = add_ip_range_owned(&[0, 0, 0, 1], &[0, 0, 0, 3]).unwrap();
        assert_eq!(
            split,
            vec![
                Cidr {
                    addr: "0.0.0.1".parse().unwrap(),
                    prefix: 32,
                },
                Cidr {
                    addr: "0.0.0.2".parse().unwrap(),
                    prefix: 31,
                },
            ]
        );
    }

    #[test]
    fn empty_default_rule_matches_everything_until_inverted() {
        let set = parse_srs(&file_of(&[default_rule(&[], 0)]));
        assert!(set.matches("anywhere.test", None, 7));
        let set = parse_srs(&file_of(&[default_rule(&[], 1)]));
        assert!(!set.matches("anywhere.test", None, 7));
    }

    #[test]
    fn unknown_matcher_and_ip_set_versions_are_rejected() {
        let mut body = vec![2, 9];
        let err = RuleSet::parse(
            RuleSetFormat::Srs,
            &zlib_srs(&file_of(&[default_rule(&body, 0)])),
        )
        .unwrap_err();
        assert!(err.contains("domain matcher version"), "{err}");
        body = vec![6, 7];
        let err = RuleSet::parse(
            RuleSetFormat::Srs,
            &zlib_srs(&file_of(&[default_rule(&body, 0)])),
        )
        .unwrap_err();
        assert!(err.contains("IP set version"), "{err}");
    }

    #[test]
    fn mrs_unknown_version_and_trailing_bytes_are_rejected() {
        let mut bad = b"MRS\x01".to_vec();
        bad.push(0);
        bad.extend(0u64.to_be_bytes());
        bad.extend(0u64.to_be_bytes());
        bad.push(2);
        let err = RuleSet::parse(RuleSetFormat::Mrs, &zstd_mrs(&bad)).unwrap_err();
        assert!(err.contains("domain set version"), "{err}");
        let mut extra = b"MRS\x01".to_vec();
        extra.push(1);
        extra.extend(0u64.to_be_bytes());
        extra.extend(0u64.to_be_bytes());
        extra.push(1);
        extra.extend(0u64.to_be_bytes());
        extra.push(0);
        let err = RuleSet::parse(RuleSetFormat::Mrs, &zstd_mrs(&extra)).unwrap_err();
        assert!(err.contains("trailing"), "{err}");
    }
}
