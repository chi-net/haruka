//! Zero-dependency ISO/IEC 18004 QR Code (Byte Mode, Versions 1..=10, ECC Level M) SVG generator.

struct VersionSpec {
    version: usize,
    size: usize,
    total_data_codewords: usize,
    ec_per_block: usize,
    group1_blocks: usize,
    group1_data: usize,
    group2_blocks: usize,
    group2_data: usize,
    alignment: &'static [usize],
}

const VERSIONS_M: &[VersionSpec] = &[
    VersionSpec {
        version: 1,
        size: 21,
        total_data_codewords: 16,
        ec_per_block: 10,
        group1_blocks: 1,
        group1_data: 16,
        group2_blocks: 0,
        group2_data: 0,
        alignment: &[],
    },
    VersionSpec {
        version: 2,
        size: 25,
        total_data_codewords: 28,
        ec_per_block: 16,
        group1_blocks: 1,
        group1_data: 28,
        group2_blocks: 0,
        group2_data: 0,
        alignment: &[6, 18],
    },
    VersionSpec {
        version: 3,
        size: 29,
        total_data_codewords: 44,
        ec_per_block: 26,
        group1_blocks: 1,
        group1_data: 44,
        group2_blocks: 0,
        group2_data: 0,
        alignment: &[6, 22],
    },
    VersionSpec {
        version: 4,
        size: 33,
        total_data_codewords: 64,
        ec_per_block: 18,
        group1_blocks: 2,
        group1_data: 32,
        group2_blocks: 0,
        group2_data: 0,
        alignment: &[6, 26],
    },
    VersionSpec {
        version: 5,
        size: 37,
        total_data_codewords: 86,
        ec_per_block: 24,
        group1_blocks: 2,
        group1_data: 43,
        group2_blocks: 0,
        group2_data: 0,
        alignment: &[6, 30],
    },
    VersionSpec {
        version: 6,
        size: 41,
        total_data_codewords: 108,
        ec_per_block: 16,
        group1_blocks: 4,
        group1_data: 27,
        group2_blocks: 0,
        group2_data: 0,
        alignment: &[6, 34],
    },
    VersionSpec {
        version: 7,
        size: 45,
        total_data_codewords: 124,
        ec_per_block: 18,
        group1_blocks: 4,
        group1_data: 31,
        group2_blocks: 0,
        group2_data: 0,
        alignment: &[6, 22, 38],
    },
    VersionSpec {
        version: 8,
        size: 49,
        total_data_codewords: 154,
        ec_per_block: 22,
        group1_blocks: 2,
        group1_data: 38,
        group2_blocks: 2,
        group2_data: 39,
        alignment: &[6, 24, 42],
    },
    VersionSpec {
        version: 9,
        size: 53,
        total_data_codewords: 182,
        ec_per_block: 22,
        group1_blocks: 3,
        group1_data: 36,
        group2_blocks: 2,
        group2_data: 37,
        alignment: &[6, 26, 46],
    },
    VersionSpec {
        version: 10,
        size: 57,
        total_data_codewords: 216,
        ec_per_block: 26,
        group1_blocks: 4,
        group1_data: 43,
        group2_blocks: 1,
        group2_data: 44,
        alignment: &[6, 28, 50],
    },
];

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut res = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            res ^= a;
        }
        let hi = (a & 0x80) != 0;
        a <<= 1;
        if hi {
            a ^= 0x1d;
        }
        b >>= 1;
    }
    res
}

fn rs_generator(degree: usize) -> Vec<u8> {
    let mut poly = vec![1u8];
    let mut root = 1u8;
    for _ in 0..degree {
        let mut next = vec![0u8; poly.len() + 1];
        for (i, &coef) in poly.iter().enumerate() {
            next[i] ^= coef;
            next[i + 1] ^= gf_mul(coef, root);
        }
        poly = next;
        root = gf_mul(root, 2);
    }
    poly
}

fn rs_remainder(data: &[u8], ec_len: usize) -> Vec<u8> {
    let gen = rs_generator(ec_len);
    let mut rem = vec![0u8; ec_len];
    for &byte in data {
        let factor = byte ^ rem[0];
        rem.copy_within(1.., 0);
        rem[ec_len - 1] = 0;
        for (slot, &g) in rem.iter_mut().zip(gen.iter().skip(1)) {
            *slot ^= gf_mul(g, factor);
        }
    }
    rem
}

fn format_bits_m(mask: u8) -> u16 {
    // ECC Level M = 00
    let data = u16::from(mask & 7);
    let mut rem = data << 10;
    for bit in (10..=14).rev() {
        if (rem & (1 << bit)) != 0 {
            rem ^= 0x537 << (bit - 10);
        }
    }
    ((data << 10) | rem) ^ 0x5412
}

fn version_bits(version: usize) -> u32 {
    let data = version as u32;
    let mut rem = data << 12;
    for bit in (12..=17).rev() {
        if (rem & (1 << bit)) != 0 {
            rem ^= 0x1f25 << (bit - 12);
        }
    }
    (data << 12) | rem
}

fn push_bits(bits: &mut Vec<bool>, value: u32, width: usize) {
    for shift in (0..width).rev() {
        bits.push(((value >> shift) & 1) != 0);
    }
}

fn select_version(byte_len: usize) -> Option<&'static VersionSpec> {
    VERSIONS_M.iter().find(|spec| {
        let count_bits = if spec.version <= 9 { 8 } else { 16 };
        let needed_bits = 4 + count_bits + byte_len * 8;
        needed_bits <= spec.total_data_codewords * 8
    })
}

fn encode_codewords(spec: &VersionSpec, data: &[u8]) -> Vec<u8> {
    let mut bits = Vec::with_capacity(spec.total_data_codewords * 8);
    // Byte mode: 0100
    push_bits(&mut bits, 0b0100, 4);
    let count_bits = if spec.version <= 9 { 8 } else { 16 };
    push_bits(&mut bits, data.len() as u32, count_bits);
    for &b in data {
        push_bits(&mut bits, u32::from(b), 8);
    }
    let capacity = spec.total_data_codewords * 8;
    let term = (capacity - bits.len()).min(4);
    for _ in 0..term {
        bits.push(false);
    }
    while bits.len() % 8 != 0 {
        bits.push(false);
    }
    let mut codewords = Vec::with_capacity(spec.total_data_codewords);
    for chunk in bits.chunks(8) {
        let mut byte = 0u8;
        for &bit in chunk {
            byte = (byte << 1) | u8::from(bit);
        }
        codewords.push(byte);
    }
    let mut pad_toggle = true;
    while codewords.len() < spec.total_data_codewords {
        codewords.push(if pad_toggle { 0xEC } else { 0x11 });
        pad_toggle = !pad_toggle;
    }

    let mut data_blocks = Vec::new();
    let mut ec_blocks = Vec::new();
    let mut cursor = 0usize;
    for _ in 0..spec.group1_blocks {
        let slice = &codewords[cursor..cursor + spec.group1_data];
        cursor += spec.group1_data;
        ec_blocks.push(rs_remainder(slice, spec.ec_per_block));
        data_blocks.push(slice.to_vec());
    }
    for _ in 0..spec.group2_blocks {
        let slice = &codewords[cursor..cursor + spec.group2_data];
        cursor += spec.group2_data;
        ec_blocks.push(rs_remainder(slice, spec.ec_per_block));
        data_blocks.push(slice.to_vec());
    }

    let max_data = data_blocks.iter().map(Vec::len).max().unwrap_or(0);
    let mut interleaved = Vec::with_capacity(
        spec.total_data_codewords + (spec.group1_blocks + spec.group2_blocks) * spec.ec_per_block,
    );
    for i in 0..max_data {
        for block in &data_blocks {
            if let Some(&b) = block.get(i) {
                interleaved.push(b);
            }
        }
    }
    for i in 0..spec.ec_per_block {
        for block in &ec_blocks {
            interleaved.push(block[i]);
        }
    }
    interleaved
}

struct Matrix {
    size: usize,
    modules: Vec<bool>,
    is_function: Vec<bool>,
}

impl Matrix {
    fn new(size: usize) -> Self {
        Self {
            size,
            modules: vec![false; size * size],
            is_function: vec![false; size * size],
        }
    }

    fn idx(&self, r: usize, c: usize) -> usize {
        r * self.size + c
    }

    fn set_function(&mut self, r: usize, c: usize, dark: bool) {
        let i = self.idx(r, c);
        self.modules[i] = dark;
        self.is_function[i] = true;
    }

    fn draw_finder(&mut self, top: isize, left: isize) {
        for dr in -1..=7 {
            for dc in -1..=7 {
                let r = top + dr;
                let c = left + dc;
                if r < 0 || c < 0 || r >= self.size as isize || c >= self.size as isize {
                    continue;
                }
                let in_outer = (0..=6).contains(&dr) && (0..=6).contains(&dc);
                let dark = in_outer
                    && (dr == 0
                        || dr == 6
                        || dc == 0
                        || dc == 6
                        || ((2..=4).contains(&dr) && (2..=4).contains(&dc)));
                self.set_function(r as usize, c as usize, dark);
            }
        }
    }

    fn draw_alignment(&mut self, center_r: usize, center_c: usize) {
        for dr in -2..=2isize {
            for dc in -2..=2isize {
                let r = (center_r as isize + dr) as usize;
                let c = (center_c as isize + dc) as usize;
                let dist = dr.abs().max(dc.abs());
                self.set_function(r, c, dist != 1);
            }
        }
    }

    fn draw_format(&mut self, mask: u8) {
        let bits = format_bits_m(mask);
        // Copy 1: around top-left finder
        for i in 0..=5 {
            self.set_function(8, i, ((bits >> (14 - i)) & 1) != 0);
        }
        self.set_function(8, 7, ((bits >> 8) & 1) != 0);
        self.set_function(8, 8, ((bits >> 7) & 1) != 0);
        self.set_function(7, 8, ((bits >> 6) & 1) != 0);
        for i in 0..6 {
            self.set_function(5 - i, 8, ((bits >> (5 - i)) & 1) != 0);
        }
        // Copy 2: bottom-left and top-right
        let n = self.size;
        for i in 0..7 {
            self.set_function(n - 1 - i, 8, ((bits >> (14 - i)) & 1) != 0);
        }
        for i in 0..8 {
            self.set_function(8, n - 8 + i, ((bits >> (7 - i)) & 1) != 0);
        }
    }

    fn draw_version(&mut self, version: usize) {
        if version < 7 {
            return;
        }
        let bits = version_bits(version);
        let n = self.size;
        for i in 0..18 {
            let dark = ((bits >> i) & 1) != 0;
            let a = n - 11 + (i % 3);
            let b = i / 3;
            self.set_function(a, b, dark);
            self.set_function(b, a, dark);
        }
    }

    fn place_data(&mut self, codewords: &[u8]) {
        let mut bit_idx = 0usize;
        let total_bits = codewords.len() * 8;
        let mut upward = true;
        let mut right = self.size as isize - 1;
        while right >= 1 {
            if right == 6 {
                right -= 1;
            }
            for step in 0..self.size {
                let r = if upward { self.size - 1 - step } else { step };
                for dx in 0..2 {
                    let c = (right - dx) as usize;
                    let i = self.idx(r, c);
                    if !self.is_function[i] {
                        let dark = if bit_idx < total_bits {
                            let byte = codewords[bit_idx >> 3];
                            let shift = 7 - (bit_idx & 7);
                            bit_idx += 1;
                            ((byte >> shift) & 1) != 0
                        } else {
                            false
                        };
                        self.modules[i] = dark;
                    }
                }
            }
            upward = !upward;
            right -= 2;
        }
    }

    fn apply_mask(&mut self, mask: u8) {
        for r in 0..self.size {
            for c in 0..self.size {
                let i = self.idx(r, c);
                if self.is_function[i] {
                    continue;
                }
                let invert = match mask {
                    0 => (r + c) % 2 == 0,
                    1 => r % 2 == 0,
                    2 => c % 3 == 0,
                    3 => (r + c) % 3 == 0,
                    4 => ((r / 2) + (c / 3)) % 2 == 0,
                    5 => (r * c) % 2 + (r * c) % 3 == 0,
                    6 => ((r * c) % 2 + (r * c) % 3) % 2 == 0,
                    7 => ((r + c) % 2 + (r * c) % 3) % 2 == 0,
                    _ => false,
                };
                if invert {
                    self.modules[i] = !self.modules[i];
                }
            }
        }
    }

    fn penalty(&self) -> usize {
        let n = self.size;
        let mut score = 0usize;
        // Rule 1: runs of 5+ same color in rows and columns
        for r in 0..n {
            let mut run = 1usize;
            let mut prev = self.modules[self.idx(r, 0)];
            for c in 1..n {
                let cur = self.modules[self.idx(r, c)];
                if cur == prev {
                    run += 1;
                } else {
                    if run >= 5 {
                        score += run - 2;
                    }
                    prev = cur;
                    run = 1;
                }
            }
            if run >= 5 {
                score += run - 2;
            }
        }
        for c in 0..n {
            let mut run = 1usize;
            let mut prev = self.modules[self.idx(0, c)];
            for r in 1..n {
                let cur = self.modules[self.idx(r, c)];
                if cur == prev {
                    run += 1;
                } else {
                    if run >= 5 {
                        score += run - 2;
                    }
                    prev = cur;
                    run = 1;
                }
            }
            if run >= 5 {
                score += run - 2;
            }
        }
        // Rule 2: 2x2 blocks
        for r in 0..n - 1 {
            for c in 0..n - 1 {
                let color = self.modules[self.idx(r, c)];
                if color == self.modules[self.idx(r, c + 1)]
                    && color == self.modules[self.idx(r + 1, c)]
                    && color == self.modules[self.idx(r + 1, c + 1)]
                {
                    score += 3;
                }
            }
        }
        // Rule 4: dark ratio balance
        let dark = self.modules.iter().filter(|&&m| m).count();
        let pct = (dark * 100) / (n * n);
        let diff = pct.abs_diff(50) / 5;
        score += diff * 10;
        score
    }
}

pub fn render_svg(text: &str) -> Result<String, String> {
    let bytes = text.as_bytes();
    let spec = select_version(bytes.len()).ok_or_else(|| "二维码内容过长".to_string())?;
    let codewords = encode_codewords(spec, bytes);

    let mut base = Matrix::new(spec.size);
    let n = spec.size;
    base.draw_finder(0, 0);
    base.draw_finder(0, (n - 7) as isize);
    base.draw_finder((n - 7) as isize, 0);
    for i in 8..n - 8 {
        base.set_function(6, i, i % 2 == 0);
        base.set_function(i, 6, i % 2 == 0);
    }
    let last = spec.alignment.len().saturating_sub(1);
    for (ri, &r) in spec.alignment.iter().enumerate() {
        for (ci, &c) in spec.alignment.iter().enumerate() {
            let overlaps_finder =
                (ri == 0 && ci == 0) || (ri == 0 && ci == last) || (ri == last && ci == 0);
            if !overlaps_finder {
                base.draw_alignment(r, c);
            }
        }
    }
    base.set_function(n - 8, 8, true);
    base.draw_format(0);
    base.draw_version(spec.version);
    base.place_data(&codewords);

    let mut best_mask = 0u8;
    let mut best_penalty = usize::MAX;
    for mask in 0..8u8 {
        let mut candidate = Matrix {
            size: base.size,
            modules: base.modules.clone(),
            is_function: base.is_function.clone(),
        };
        candidate.apply_mask(mask);
        candidate.draw_format(mask);
        let p = candidate.penalty();
        if p < best_penalty {
            best_penalty = p;
            best_mask = mask;
        }
    }
    base.apply_mask(best_mask);
    base.draw_format(best_mask);

    const QUIET: usize = 4;
    let full = n + QUIET * 2;
    let mut path = String::with_capacity(n * n * 4);
    for r in 0..n {
        let mut c = 0;
        while c < n {
            if base.modules[base.idx(r, c)] {
                let start = c;
                while c < n && base.modules[base.idx(r, c)] {
                    c += 1;
                }
                let w = c - start;
                use std::fmt::Write;
                let _ = write!(path, "M{} {}h{}v1h-{}z", start + QUIET, r + QUIET, w, w);
            } else {
                c += 1;
            }
        }
    }
    Ok(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {full} {full}\" shape-rendering=\"crispEdges\"><rect width=\"{full}\" height=\"{full}\" fill=\"#ffffff\"/><path d=\"{path}\" fill=\"#000000\"/></svg>"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_and_version_bits_match_iso_spec() {
        assert_eq!(format_bits_m(0), 0x5412);
        assert_eq!(format_bits_m(1), 0x5125);
        assert_eq!(format_bits_m(2), 0x5E7C);
        assert_eq!(version_bits(7), 0x07C94);
    }

    #[test]
    fn renders_valid_svg_for_short_and_long_aa_urls() {
        let short = render_svg("http://localhost:3000/aa/s/abc123").unwrap();
        assert!(short.starts_with("<svg "));
        assert!(short.contains("fill=\"#ffffff\""));
        assert!(short.contains("fill=\"#000000\""));
        let long = render_svg(
            "https://haruka.example.com/aa/s/ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefg",
        )
        .unwrap();
        assert!(long.contains("viewBox=\"0 0 49 49\"") || long.contains("viewBox=\"0 0 45 45\""));
    }
}
