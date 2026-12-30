//! Minimal QR code encoder (byte mode, error correction level M) for receive addresses.
//!
//! Written here so the wallet panel can draw a QR code without a new dependency and
//! without loading anything from the network (the page's CSP only allows local assets).
//! Versions 1 to 10 are supported, which covers any BBC address.

/// Total codewords (data + error correction) for versions 1..=10.
const TOTAL_CODEWORDS: [usize; 11] = [0, 26, 44, 70, 100, 134, 172, 196, 242, 292, 346];
/// Error correction codewords for level M, versions 1..=10.
const EC_CODEWORDS_M: [usize; 11] = [0, 10, 16, 26, 36, 48, 64, 72, 88, 110, 130];
/// Error correction blocks for level M, versions 1..=10.
const EC_BLOCKS_M: [usize; 11] = [0, 1, 1, 1, 2, 2, 4, 4, 4, 5, 5];

/// A finished QR symbol: `size` x `size` modules, `true` = dark.
pub struct Qr {
    /// Modules per side.
    pub size: usize,
    dark: Vec<bool>,
    reserved: Vec<bool>,
}

impl Qr {
    /// Whether the module at (`row`, `col`) is dark.
    pub fn get(&self, row: usize, col: usize) -> bool {
        self.dark
            .get(row.saturating_mul(self.size).saturating_add(col))
            .copied()
            .unwrap_or(false)
    }

    fn idx(&self, row: usize, col: usize) -> usize {
        row * self.size + col
    }

    fn set(&mut self, row: usize, col: usize, dark: bool, reserved: bool) {
        if row < self.size && col < self.size {
            let i = self.idx(row, col);
            if let Some(d) = self.dark.get_mut(i) {
                *d = dark;
            }
            if reserved && let Some(r) = self.reserved.get_mut(i) {
                *r = true;
            }
        }
    }

    fn is_reserved(&self, row: usize, col: usize) -> bool {
        self.reserved
            .get(self.idx(row, col))
            .copied()
            .unwrap_or(true)
    }

    /// SVG with a 4-module quiet zone. Dark modules are black on white so scanners read it
    /// in both themes.
    pub fn to_svg(&self) -> String {
        let quiet = 4;
        let side = self.size + quiet * 2;
        let mut path = String::new();
        for r in 0..self.size {
            for c in 0..self.size {
                if self.get(r, c) {
                    path.push_str(&format!("M{} {}h1v1h-1z", c + quiet, r + quiet));
                }
            }
        }
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {side} {side}\" shape-rendering=\"crispEdges\" role=\"img\" aria-label=\"QR code of the receive address\"><rect width=\"{side}\" height=\"{side}\" fill=\"#fff\"/><path d=\"{path}\" fill=\"#000\"/></svg>"
        )
    }
}

fn gf_tables() -> ([u8; 512], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    for (i, slot) in exp.iter_mut().enumerate().take(255) {
        *slot = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11d;
        }
    }
    for i in 255..512 {
        exp[i] = exp[i - 255];
    }
    (exp, log)
}

fn gf_mul(exp: &[u8; 512], log: &[u8; 256], a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    let i = usize::from(log[usize::from(a)]) + usize::from(log[usize::from(b)]);
    exp[i]
}

fn rs_generator(degree: usize, exp: &[u8; 512], log: &[u8; 256]) -> Vec<u8> {
    let mut poly = vec![1u8];
    for i in 0..degree {
        let mut next = vec![0u8; poly.len() + 1];
        for (j, &c) in poly.iter().enumerate() {
            next[j] ^= c;
            next[j + 1] ^= gf_mul(exp, log, c, exp[i]);
        }
        poly = next;
    }
    poly
}

fn rs_remainder(data: &[u8], generator: &[u8], exp: &[u8; 512], log: &[u8; 256]) -> Vec<u8> {
    let degree = generator.len() - 1;
    let mut res = vec![0u8; data.len() + degree];
    res[..data.len()].copy_from_slice(data);
    for i in 0..data.len() {
        let coef = res[i];
        if coef != 0 {
            for (j, &g) in generator.iter().enumerate() {
                res[i + j] ^= gf_mul(exp, log, g, coef);
            }
        }
    }
    res[data.len()..].to_vec()
}

fn data_capacity_bytes(version: usize) -> usize {
    let bits = (TOTAL_CODEWORDS[version] - EC_CODEWORDS_M[version]) * 8;
    bits.saturating_sub(4 + 8) / 8
}

/// Encode `text` as a QR code (byte mode, level M).
pub fn encode(text: &str) -> Option<Qr> {
    let bytes = text.as_bytes();
    let version = (1..=10).find(|&v| bytes.len() <= data_capacity_bytes(v))?;
    let data_cw = TOTAL_CODEWORDS[version] - EC_CODEWORDS_M[version];

    // Bit stream: mode 0100, 8-bit length, data, terminator, padding.
    let mut bits: Vec<bool> = Vec::new();
    let push = |bits: &mut Vec<bool>, value: u32, n: usize| {
        for k in (0..n).rev() {
            bits.push((value >> k) & 1 == 1);
        }
    };
    push(&mut bits, 0b0100, 4);
    push(&mut bits, bytes.len() as u32, 8);
    for &b in bytes {
        push(&mut bits, u32::from(b), 8);
    }
    let capacity_bits = data_cw * 8;
    let term = 4.min(capacity_bits.saturating_sub(bits.len()));
    bits.extend(std::iter::repeat_n(false, term));
    while !bits.len().is_multiple_of(8) {
        bits.push(false);
    }
    let mut data: Vec<u8> = bits
        .chunks(8)
        .map(|c| c.iter().fold(0u8, |acc, &b| (acc << 1) | u8::from(b)))
        .collect();
    let mut pad = 0xecu8;
    while data.len() < data_cw {
        data.push(pad);
        pad = if pad == 0xec { 0x11 } else { 0xec };
    }

    // Split into blocks, compute EC, interleave.
    let (exp, log) = gf_tables();
    let blocks = EC_BLOCKS_M[version];
    let total = TOTAL_CODEWORDS[version];
    let group2 = total % blocks;
    let group1 = blocks - group2;
    let data_g1 = data_cw / blocks;
    let ec_count = total / blocks - data_g1;
    let generator = rs_generator(ec_count, &exp, &log);
    let mut dblocks: Vec<Vec<u8>> = Vec::new();
    let mut eblocks: Vec<Vec<u8>> = Vec::new();
    let mut offset = 0;
    for b in 0..blocks {
        let len = if b < group1 { data_g1 } else { data_g1 + 1 };
        let block = data[offset..offset + len].to_vec();
        offset += len;
        eblocks.push(rs_remainder(&block, &generator, &exp, &log));
        dblocks.push(block);
    }
    let mut codewords = Vec::with_capacity(total);
    let max_data = dblocks.iter().map(Vec::len).max().unwrap_or(0);
    for i in 0..max_data {
        for b in &dblocks {
            if let Some(&v) = b.get(i) {
                codewords.push(v);
            }
        }
    }
    for i in 0..ec_count {
        for b in &eblocks {
            if let Some(&v) = b.get(i) {
                codewords.push(v);
            }
        }
    }

    let size = version * 4 + 17;
    let mut qr = Qr {
        size,
        dark: vec![false; size * size],
        reserved: vec![false; size * size],
    };
    draw_function_patterns(&mut qr, version);
    draw_codewords(&mut qr, &codewords);

    // Pick the mask with the lowest penalty.
    let mut best = 0;
    let mut best_penalty = u64::MAX;
    for mask in 0..8 {
        draw_format(&mut qr, mask);
        apply_mask(&mut qr, mask);
        let p = penalty(&qr);
        if p < best_penalty {
            best_penalty = p;
            best = mask;
        }
        apply_mask(&mut qr, mask);
    }
    apply_mask(&mut qr, best);
    draw_format(&mut qr, best);
    Some(qr)
}

fn draw_function_patterns(qr: &mut Qr, version: usize) {
    let size = qr.size as isize;
    for (r0, c0) in [(0isize, 0isize), (size - 7, 0), (0, size - 7)] {
        for r in -1..=7isize {
            for c in -1..=7isize {
                let rr = r0 + r;
                let cc = c0 + c;
                if rr < 0 || cc < 0 || rr >= size || cc >= size {
                    continue;
                }
                let dark = (0..=6).contains(&r) && (c == 0 || c == 6)
                    || (0..=6).contains(&c) && (r == 0 || r == 6)
                    || (2..=4).contains(&r) && (2..=4).contains(&c);
                qr.set(rr as usize, cc as usize, dark, true);
            }
        }
    }
    for i in 8..qr.size - 8 {
        qr.set(i, 6, i.is_multiple_of(2), true);
        qr.set(6, i, i.is_multiple_of(2), true);
    }
    if version >= 2 {
        let positions = alignment_positions(version);
        let n = positions.len();
        for (i, &r) in positions.iter().enumerate() {
            for (j, &c) in positions.iter().enumerate() {
                if (i == 0 && j == 0) || (i == 0 && j == n - 1) || (i == n - 1 && j == 0) {
                    continue;
                }
                for dr in -2isize..=2 {
                    for dc in -2isize..=2 {
                        let dark = dr.abs() == 2 || dc.abs() == 2 || (dr == 0 && dc == 0);
                        qr.set(
                            (r as isize + dr) as usize,
                            (c as isize + dc) as usize,
                            dark,
                            true,
                        );
                    }
                }
            }
        }
    }
    // Reserve format areas (values written later) and the dark module.
    draw_format(qr, 0);
    if version >= 7 {
        draw_version(qr, version);
    }
}

fn alignment_positions(version: usize) -> Vec<usize> {
    if version == 1 {
        return Vec::new();
    }
    let count = version / 7 + 2;
    let size = version * 4 + 17;
    let intervals = (size - 13).div_ceil(2 * count - 2) * 2;
    let mut positions = vec![size - 7];
    for i in 1..count - 1 {
        positions.push(positions[i - 1] - intervals);
    }
    positions.push(6);
    positions.reverse();
    positions
}

fn draw_version(qr: &mut Qr, version: usize) {
    let mut rem = version as u32;
    for _ in 0..12 {
        rem = (rem << 1) ^ ((rem >> 11) * 0x1f25);
    }
    let bits = ((version as u32) << 12) | rem;
    let size = qr.size;
    for i in 0..18 {
        let bit = (bits >> i) & 1 == 1;
        let a = size - 11 + i % 3;
        let b = i / 3;
        qr.set(b, a, bit, true);
        qr.set(a, b, bit, true);
    }
}

fn draw_format(qr: &mut Qr, mask: u32) {
    // Level M has format bits 00.
    let data = mask;
    let mut rem = data;
    for _ in 0..10 {
        rem = (rem << 1) ^ ((rem >> 9) * 0x537);
    }
    let bits = ((data << 10) | rem) ^ 0x5412;
    let size = qr.size;
    let bit = |i: u32| (bits >> i) & 1 == 1;
    for i in 0..6 {
        qr.set(i, 8, bit(i as u32), true);
    }
    qr.set(7, 8, bit(6), true);
    qr.set(8, 8, bit(7), true);
    qr.set(8, 7, bit(8), true);
    for i in 9..15 {
        qr.set(8, 14 - i, bit(i as u32), true);
    }
    for i in 0..8 {
        qr.set(8, size - 1 - i, bit(i as u32), true);
    }
    for i in 8..15 {
        qr.set(size - 15 + i, 8, bit(i as u32), true);
    }
    qr.set(size - 8, 8, true, true);
}

fn draw_codewords(qr: &mut Qr, data: &[u8]) {
    let size = qr.size as isize;
    let mut inc: isize = -1;
    let mut row: isize = size - 1;
    let mut bit_index: i32 = 7;
    let mut byte_index = 0usize;
    let mut col = size - 1;
    while col > 0 {
        if col == 6 {
            col -= 1;
        }
        loop {
            for c in 0..2 {
                let cc = col - c;
                if !qr.is_reserved(row as usize, cc as usize) {
                    let mut dark = false;
                    if let Some(&b) = data.get(byte_index) {
                        dark = (b >> bit_index) & 1 == 1;
                    }
                    qr.set(row as usize, cc as usize, dark, false);
                    bit_index -= 1;
                    if bit_index == -1 {
                        byte_index += 1;
                        bit_index = 7;
                    }
                }
            }
            row += inc;
            if row < 0 || row >= size {
                row -= inc;
                inc = -inc;
                break;
            }
        }
        col -= 2;
    }
}

fn mask_at(mask: u32, i: usize, j: usize) -> bool {
    match mask {
        0 => (i + j).is_multiple_of(2),
        1 => i.is_multiple_of(2),
        2 => j.is_multiple_of(3),
        3 => (i + j).is_multiple_of(3),
        4 => (i / 2 + j / 3).is_multiple_of(2),
        5 => (i * j) % 2 + (i * j) % 3 == 0,
        6 => ((i * j) % 2 + (i * j) % 3).is_multiple_of(2),
        _ => ((i * j) % 3 + (i + j) % 2).is_multiple_of(2),
    }
}

fn apply_mask(qr: &mut Qr, mask: u32) {
    for r in 0..qr.size {
        for c in 0..qr.size {
            if !qr.is_reserved(r, c) && mask_at(mask, r, c) {
                let i = qr.idx(r, c);
                if let Some(d) = qr.dark.get_mut(i) {
                    *d = !*d;
                }
            }
        }
    }
}

fn penalty(qr: &Qr) -> u64 {
    let size = qr.size;
    let mut points = 0u64;
    // N1: runs of 5 or more same-colour modules.
    for a in 0..size {
        for horizontal in [true, false] {
            let mut run = 1u64;
            for b in 1..size {
                let (cur, prev) = if horizontal {
                    (qr.get(a, b), qr.get(a, b - 1))
                } else {
                    (qr.get(b, a), qr.get(b - 1, a))
                };
                if cur == prev {
                    run += 1;
                } else {
                    if run >= 5 {
                        points += 3 + run - 5;
                    }
                    run = 1;
                }
            }
            if run >= 5 {
                points += 3 + run - 5;
            }
        }
    }
    // N2: 2x2 blocks of one colour.
    for r in 0..size - 1 {
        for c in 0..size - 1 {
            let v = qr.get(r, c);
            if v == qr.get(r, c + 1) && v == qr.get(r + 1, c) && v == qr.get(r + 1, c + 1) {
                points += 3;
            }
        }
    }
    // N3: finder-like patterns.
    let p1 = [
        true, false, true, true, true, false, true, false, false, false, false,
    ];
    let p2 = [
        false, false, false, false, true, false, true, true, true, false, true,
    ];
    for a in 0..size {
        for b in 0..size.saturating_sub(10) {
            let row: Vec<bool> = (0..11).map(|k| qr.get(a, b + k)).collect();
            let col: Vec<bool> = (0..11).map(|k| qr.get(b + k, a)).collect();
            if row == p1 || row == p2 {
                points += 40;
            }
            if col == p1 || col == p2 {
                points += 40;
            }
        }
    }
    // N4: dark module proportion.
    let dark = qr.dark.iter().filter(|d| **d).count() as u64;
    let total = (size * size) as u64;
    let pct = dark * 100 / total.max(1);
    let k = (pct as i64 - 50).unsigned_abs() / 5;
    points += k * 10;
    points
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(q: &Qr) -> String {
        let mut s = String::new();
        for r in 0..q.size {
            for c in 0..q.size {
                s.push(if q.get(r, c) { '#' } else { '.' });
            }
            s.push('\n');
        }
        s
    }

    #[test]
    fn matches_reference_encoder_for_bbc_address() {
        let q = encode("bbc1qqqqsyqcyq5rqwzqfpg9scrgwpugpzysnzs23v9ccrydpk8qarc0stq52jh").unwrap();
        let expected = "#######.....###.###.###.#.#.#.#######\n#.....#..#...#.#####.....#.#..#.....#\n#.###.#.####.#..#.#####.#..##.#.###.#\n#.###.#.##..#.#..#.##.#..####.#.###.#\n#.###.#.#.###..##..##..#..#.#.#.###.#\n#.....#.########..#...#....##.#.....#\n#######.#.#.#.#.#.#.#.#.#.#.#.#######\n........#.#...##........#.###........\n#.#####..#...###..#.######.##.#####..\n..###..###.#..####...#....#.##.#.#...\n.##...#.#.#.##....#.#..##..##.#...###\n.#.##....#..#.#.#....###..#..#..#....\n#.##.##.#..#.##.##..#.##.########.#.#\n#.#.##.##..#.#..##.######.#..#.#.#...\n#.#...#####.#.####..##....###.##..###\n#.###..##.#.#....#######..##.##..#.#.\n####.##.......###....#...#.######.#.#\n##...#.#.#.##..#..#.###.#.#.#....#...\n##.#..#####...######.....###...######\n#####..##....#.#...###..#.##.##.#....\n#.#..####.#....###.#..#.#########.#.#\n.###....###...#...###..#..#.##.#.#...\n####.###....#.##..#.#.#.##.##.##...##\n######.##..#.#......#...#..#.##....##\n..#.###.##..#.##..#.###.###.###.#.#..\n#...#..###.##..###...#...#...#.#.##..\n#.#.####.#....#..#..#.####.##.#....##\n#.#.#....###....#.#..###.....##....#.\n#....##.##.#.#..##..#.##.###########.\n........#..####..#.#####.##.#...##.#.\n#######...##...###...#..##..#.#.#...#\n#.....#.#.#####..##..###....#...#....\n#.###.#.#.##.####....#..#########.###\n#.###.#.####.###.##.###.#...#####..#.\n#.###.#.#.###.######..#.#..#...#.#..#\n#.....#..##..#.#..#####.#.###.##....#\n#######.#.....####.##.#####.......###\n";
        assert_eq!(q.size, 37);
        assert_eq!(render(&q), expected);
    }
}
