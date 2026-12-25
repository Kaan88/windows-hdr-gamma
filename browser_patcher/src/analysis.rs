//! Read-only analysis of a Chromium DLL (`msedge.dll`, `chrome.dll`, ...).
//!
//! Chromium builds its BT.709/sRGB color spaces from two constants: the sRGB
//! transfer function and, right after it, the BT.709 gamut. Every such load is
//! RIP-relative, so it can be pointed at another transfer function by changing
//! only its 32-bit displacement. This does not depend on how many loads there
//! are or how the compiler arranged them, so it survives most browser updates.
//!
//! Based on the layout-independent analyzer of Browser Gamma Fix
//! (<https://github.com/mrsaliericz/browser-gamma-fix>, MIT).

use memchr::memmem;

use crate::{
    Error, Result,
    output::{self, OutputPlan},
};

pub const TRANSFER_LEN: usize = 28;
pub const GAMUT_LEN: usize = 36;

/// `skcms_TransferFunction`: g, a, b, c, d, e, f as little-endian floats.
pub type Transfer = [u8; TRANSFER_LEN];

/// `SkNamedTransferFn::kSRGB`
pub const SRGB_TRANSFER: Transfer = [
    0x9A, 0x99, 0x19, 0x40, 0x6E, 0xA7, 0x72, 0x3F, 0x19, 0x89, 0x55, 0x3D, 0x91, 0x83, 0x9E, 0x3D,
    0xE6, 0xAE, 0x25, 0x3D, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// `SkNamedGamut::kSRGB`
pub const SRGB_GAMUT: [u8; GAMUT_LEN] = [
    0x00, 0x44, 0xDF, 0x3E, 0x00, 0x32, 0xC5, 0x3E, 0x00, 0x80, 0x12, 0x3E, 0x00, 0xD4, 0x63, 0x3E,
    0x00, 0x85, 0x37, 0x3F, 0x00, 0x40, 0x78, 0x3D, 0x00, 0x00, 0x64, 0x3C, 0x00, 0xD0, 0xC6, 0x3D,
    0x00, 0xCF, 0x36, 0x3F,
];

/// Fewer paired loads mean this is not the color space constructor constant.
const MIN_PAIRED: usize = 16;
/// Many unpaired loads mean this is a constant Skia uses for other things too.
const MAX_UNPAIRED: usize = 16;
/// The gamut has to be the next RIP-relative load within this many bytes.
const GAMUT_WINDOW: usize = 64;
/// The gamut constant lies at most this far in front of the transfer function.
const MAX_GAMUT_DISTANCE: u32 = 0x60;

const PAGE: u32 = 0x1000;
/// Zero bytes left untouched on both sides of the constant we add.
const SLACK_GUARD: u32 = 16;

const SCN_INITIALIZED_DATA: u32 = 0x0000_0040;
const SCN_DISCARDABLE: u32 = 0x0200_0000;
const SCN_EXECUTE: u32 = 0x2000_0000;
const SCN_READ: u32 = 0x4000_0000;
const SCN_WRITE: u32 = 0x8000_0000;

/// Transfer function of a plain power curve.
pub fn pure_gamma(gamma: f32) -> Transfer {
    let mut out = [0; TRANSFER_LEN];
    out[..4].copy_from_slice(&gamma.to_le_bytes());
    out[4..8].copy_from_slice(&1f32.to_le_bytes());
    out
}

/// Inverse of [`pure_gamma`]; `None` for anything else.
pub fn parse_pure_gamma(transfer: &Transfer) -> Option<f32> {
    let gamma = f32::from_le_bytes(transfer[..4].try_into().ok()?);
    (gamma.is_finite() && gamma > 0.0 && pure_gamma(gamma) == *transfer).then_some(gamma)
}

/// Whether the numbers can be a transfer function at all. The gamut constant
/// also follows other data in memory, which is then no color space.
pub fn is_transfer(transfer: &Transfer) -> bool {
    let number =
        |index: usize| f32::from_le_bytes(transfer[index * 4..index * 4 + 4].try_into().unwrap());
    let [g, a, b, c, d] = [0, 1, 2, 3, 4].map(number);
    (0..7).all(|index| number(index).is_finite())
        && g > 0.0
        && a > 0.0
        && c >= 0.0
        && d >= 0.0
        && a * d + b >= 0.0
}

/// One instruction that loads (part of) the sRGB transfer function.
#[derive(Debug, Clone, PartialEq)]
pub struct Site {
    pub rva: u32,
    /// Complete instruction; the last four bytes are the RIP displacement.
    pub original: Vec<u8>,
    /// Offset into the transfer function that is loaded.
    pub offset: u32,
}

impl Site {
    /// The same instruction, loading from the constant at `transfer_rva`.
    pub fn redirected(&self, transfer_rva: u32) -> Vec<u8> {
        let mut out = self.original.clone();
        let end = self.rva + out.len() as u32;
        let displacement = (transfer_rva + self.offset).wrapping_sub(end);
        let at = out.len() - 4;
        out[at..].copy_from_slice(&displacement.to_le_bytes());
        out
    }
}

/// Everything needed to patch one build of a browser DLL.
#[derive(Debug, Clone)]
pub struct Plan {
    pub gamut_rva: u32,
    pub srgb_rva: u32,
    /// Unused zero bytes behind a read-only section, home of our own curve.
    pub slack_rva: u32,
    pub sites: Vec<Site>,
    /// Loads that belong to other color spaces and are left alone.
    pub unpaired: usize,
    /// The detour for the browser process, or why this build cannot have it.
    pub output: std::result::Result<OutputPlan, String>,
}

impl Plan {
    /// Byte spans in `.text` where a suspended thread must not sit while
    /// sites are redirected, including the gap between paired split loads.
    pub fn code_ranges(&self) -> Vec<(u32, u32)> {
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        for site in &self.sites {
            let end = site.rva + site.original.len() as u32;
            match ranges.last_mut() {
                Some((cluster_start, cluster_end)) if site.rva - *cluster_start <= 24 => {
                    *cluster_end = (*cluster_end).max(end);
                }
                _ => ranges.push((site.rva, end)),
            }
        }
        ranges
    }
}

#[derive(Debug)]
pub(crate) struct Section<'a> {
    pub name: &'a [u8],
    pub rva: u32,
    pub virtual_size: u32,
    pub flags: u32,
    pub raw: &'a [u8],
}

impl Section<'_> {
    fn is_constant_data(&self) -> bool {
        self.flags & (SCN_INITIALIZED_DATA | SCN_READ) == SCN_INITIALIZED_DATA | SCN_READ
            && self.flags & (SCN_EXECUTE | SCN_WRITE | SCN_DISCARDABLE) == 0
    }
}

fn bytes_at(data: &[u8], offset: usize, len: usize) -> Result<&[u8]> {
    offset
        .checked_add(len)
        .and_then(|end| data.get(offset..end))
        .ok_or_else(|| Error::unsupported("truncated PE file"))
}

fn u32_at(data: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        bytes_at(data, offset, 4)?.try_into().unwrap(),
    ))
}

fn u16_at(data: &[u8], offset: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        bytes_at(data, offset, 2)?.try_into().unwrap(),
    ))
}

pub(crate) fn text_section<'a, 'b>(sections: &'b [Section<'a>]) -> Result<&'b Section<'a>> {
    sections
        .iter()
        .find(|section| section.name == b".text")
        .ok_or_else(|| Error::unsupported("no .text section"))
}

pub(crate) fn parse_sections(image: &[u8]) -> Result<Vec<Section<'_>>> {
    let pe = u32_at(image, 0x3C)? as usize;
    if bytes_at(image, pe, 4)? != b"PE\0\0" {
        return Err(Error::unsupported("not a PE file"));
    }
    if u16_at(image, pe + 4)? != 0x8664 {
        return Err(Error::unsupported("not an x64 DLL"));
    }

    let count = u16_at(image, pe + 6)? as usize;
    let table = pe + 24 + u16_at(image, pe + 20)? as usize;

    (0..count)
        .map(|index| {
            let entry = bytes_at(image, table + index * 40, 40)?;
            let name = &entry[..8];
            let name = &name[..name.iter().position(|&b| b == 0).unwrap_or(8)];
            let raw_size = u32_at(entry, 16)? as usize;
            let raw_offset = u32_at(entry, 20)? as usize;
            Ok(Section {
                name,
                virtual_size: u32_at(entry, 8)?,
                rva: u32_at(entry, 12)?,
                flags: u32_at(entry, 36)?,
                raw: bytes_at(image, raw_offset, raw_size)?,
            })
        })
        .collect()
}

/// A RIP-relative load or address computation.
struct Reference {
    len: usize,
    target: u32,
    /// Bytes the instruction reads; `None` for `lea`, which passes an address.
    width: Option<usize>,
}

/// Recognizes lea/mov r64, SSE and VEX vector loads with RIP-relative operands.
/// All of them keep the displacement in their last four bytes.
fn reference_at(text: &[u8], text_rva: u32, position: usize) -> Option<Reference> {
    let code = text.get(position..)?;
    let rip = |modrm: u8| modrm & 0xC7 == 0x05;
    let vector = |opcode: u8| matches!(opcode, 0x10 | 0x28 | 0x6F);
    let vex_width = |byte: u8| Some(if byte & 0x04 != 0 { 32 } else { 16 });

    let (len, width) = match *code {
        [0x48 | 0x49 | 0x4C | 0x4D, 0x8D, m, ..] if rip(m) => (7, None),
        [0x48 | 0x49 | 0x4C | 0x4D, 0x8B, m, ..] if rip(m) => (7, Some(8)),
        [0x0F, op, m, ..] if vector(op) && rip(m) => (7, Some(16)),
        [0xC5, vex, op, m, ..] if vector(op) && rip(m) => (8, vex_width(vex)),
        [0xC4, _, vex, op, m, ..] if vector(op) && rip(m) => (9, vex_width(vex)),
        _ => return None,
    };

    let displacement = u32::from_le_bytes(code.get(len - 4..len)?.try_into().ok()?);
    let end = text_rva + (position + len) as u32;
    Some(Reference {
        len,
        target: end.wrapping_add(displacement),
        width,
    })
}

/// A load found by [`transfer_loads`], relative to the transfer function.
struct Load {
    position: usize,
    len: usize,
    offset: u32,
    width: Option<usize>,
}

/// All loads whose target lies inside the transfer function at `srgb_rva`.
fn transfer_loads(text: &[u8], text_rva: u32, srgb_rva: u32) -> Vec<Load> {
    let mut loads = Vec::new();

    // The displacement is cheap to test, so look at the opcode only on a hit.
    for (at, window) in text.windows(4).enumerate() {
        let displacement = u32::from_le_bytes([window[0], window[1], window[2], window[3]]);
        let target = (text_rva + at as u32 + 4).wrapping_add(displacement);
        let offset = target.wrapping_sub(srgb_rva);
        if offset >= TRANSFER_LEN as u32 {
            continue;
        }

        for len in [7, 8, 9] {
            let Some(position) = (at + 4).checked_sub(len) else {
                continue;
            };
            if let Some(found) = reference_at(text, text_rva, position)
                && found.len == len
            {
                loads.push(Load {
                    position,
                    len,
                    offset,
                    width: found.width,
                });
                break;
            }
        }
    }

    loads
}

/// Groups loads that together copy one transfer function.
///
/// Edge passes the address once (`lea`), Chrome copies 28 bytes with two
/// 16-byte loads at +0 and +12, in either order.
fn group_uses(loads: Vec<Load>) -> Vec<Vec<Load>> {
    let mut uses: Vec<Vec<Load>> = Vec::new();
    for load in loads {
        match uses.last_mut() {
            Some(cluster)
                if load.position - cluster[0].position <= 24
                    && cluster.iter().all(|other| other.offset != load.offset) =>
            {
                cluster.push(load)
            }
            _ => uses.push(vec![load]),
        }
    }
    uses
}

/// Whether the loads cover the whole function. Partial copies are never
/// touched, so a curve cannot end up half sRGB and half gamma.
fn is_complete(cluster: &[Load]) -> bool {
    if let [only] = cluster
        && only.width.is_none()
    {
        return only.offset == 0;
    }
    if cluster.len() > 2 || cluster.iter().any(|load| load.width.is_none()) {
        return false;
    }
    (0..TRANSFER_LEN).all(|byte| {
        cluster.iter().any(|load| {
            let start = load.offset as usize;
            (start..start + load.width.unwrap_or(0)).contains(&byte)
        })
    })
}

/// Whether the next RIP-relative load after the cluster is the BT.709 gamut.
fn is_followed_by_gamut(text: &[u8], text_rva: u32, cluster: &[Load], gamut_rva: u32) -> bool {
    let Some(last) = cluster.last() else {
        return false;
    };
    let start = last.position + last.len;
    (start..start + GAMUT_WINDOW)
        .filter_map(|position| Some((position, reference_at(text, text_rva, position)?)))
        .find(|(position, found)| position + found.len <= start + GAMUT_WINDOW)
        .is_some_and(|(_, found)| found.target == gamut_rva)
}

/// Unused zero bytes between the end of a read-only section and its last page.
///
/// Windows maps whole pages, so these bytes exist in memory but belong to
/// nothing. `alignment_of` keeps the alignment that aligned loads rely on.
fn find_slack(sections: &[Section<'_>], alignment_of: u32) -> Option<u32> {
    let mut candidates: Vec<_> = sections.iter().filter(|s| s.is_constant_data()).collect();
    candidates.sort_by_key(|section| section.name != b".rdata");

    candidates.into_iter().find_map(|section| {
        let end = section.rva.checked_add(section.virtual_size)?;
        let page_end = end.checked_next_multiple_of(PAGE)?;
        let first = end + SLACK_GUARD;
        let start = first + (alignment_of.wrapping_sub(first) & 15);
        let tail = section.raw.get(section.virtual_size as usize..);
        let fits = start + TRANSFER_LEN as u32 + SLACK_GUARD <= page_end;
        (fits && tail.unwrap_or_default().iter().all(|&b| b == 0)).then_some(start)
    })
}

/// Finds all loads to redirect in the DLL file `image`.
pub fn analyze(image: &[u8]) -> Result<Plan> {
    let sections = parse_sections(image)?;
    let text = text_section(&sections)?;

    let mut blocks = Vec::new();
    for section in sections.iter().filter(|s| s.is_constant_data()) {
        let find = |needle: &[u8]| -> Vec<u32> {
            memmem::find_iter(section.raw, needle)
                .map(|offset| section.rva + offset as u32)
                .collect()
        };
        let gamuts = find(&SRGB_GAMUT);
        for srgb in find(&SRGB_TRANSFER) {
            let near = |gamut: &&u32| **gamut < srgb && srgb - **gamut <= MAX_GAMUT_DISTANCE;
            let mut near = gamuts.iter().filter(near);
            if let (Some(&gamut), None) = (near.next(), near.next()) {
                blocks.push((gamut, srgb));
            }
        }
    }

    let mut accepted = Vec::new();
    let mut rejected = Vec::new();
    for (gamut_rva, srgb_rva) in blocks {
        let uses = group_uses(transfer_loads(text.raw, text.rva, srgb_rva));
        let (paired, unpaired): (Vec<_>, Vec<_>) = uses.into_iter().partition(|cluster| {
            is_complete(cluster) && is_followed_by_gamut(text.raw, text.rva, cluster, gamut_rva)
        });

        if paired.len() < MIN_PAIRED || unpaired.len() > MAX_UNPAIRED {
            rejected.push(format!(
                "{srgb_rva:#X}: {} BT.709 loads, {} others",
                paired.len(),
                unpaired.len()
            ));
            continue;
        }

        let sites = paired.iter().flatten().map(|load| Site {
            rva: text.rva + load.position as u32,
            original: text.raw[load.position..load.position + load.len].to_vec(),
            offset: load.offset,
        });
        accepted.push((gamut_rva, srgb_rva, sites.collect(), unpaired.len()));
    }

    if accepted.len() != 1 {
        return Err(Error::Unsupported(format!(
            "expected one sRGB constant, found {} (rejected: [{}])",
            accepted.len(),
            rejected.join("; ")
        )));
    }

    let (gamut_rva, srgb_rva, sites, unpaired) = accepted.remove(0);
    let slack_rva = find_slack(&sections, srgb_rva)
        .ok_or_else(|| Error::unsupported("no unused space for the gamma curve"))?;

    let output = match output::analyze(&sections) {
        Err(Error::Unsupported(reason)) => Err(reason),
        other => Ok(other?),
    };

    Ok(Plan {
        gamut_rva,
        srgb_rva,
        slack_rva,
        sites,
        unpaired,
        output,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const TEXT_RVA: u32 = 0x1000;
    const TEXT_LEN: usize = 0x2000;
    const RDATA_RVA: u32 = 0x3000;
    const RDATA_LEN: usize = 0x400;
    const RAW_TEXT: usize = 0x400;
    const RAW_RDATA: usize = RAW_TEXT + TEXT_LEN;

    const GAMUT: u32 = RDATA_RVA + 0x100;
    const SRGB: u32 = GAMUT + 0x28;
    const OTHER_GAMUT: u32 = RDATA_RVA + 0x200;

    /// Minimal PE file with a code and a constant section.
    pub(crate) struct Image(pub Vec<u8>);

    impl Image {
        pub fn new() -> Self {
            let mut image = Image(vec![0; RAW_RDATA + RDATA_LEN]);
            image.0[0x3C] = 0x80;
            image.raw(0x80, b"PE\0\0\x64\x86\x02\0");
            for (index, (name, rva, size, raw, flags)) in [
                (b".text\0\0\0", TEXT_RVA, TEXT_LEN, RAW_TEXT, 0x6000_0020u32),
                (b".rdata\0\0", RDATA_RVA, RDATA_LEN, RAW_RDATA, 0x4000_0040),
            ]
            .into_iter()
            .enumerate()
            {
                let entry = 0x98 + index * 40;
                image.raw(entry, name);
                for (field, value) in [
                    (8, size as u32),
                    (12, rva),
                    (16, size as u32),
                    (20, raw as u32),
                    (36, flags),
                ] {
                    image.raw(entry + field, &value.to_le_bytes());
                }
            }
            image.raw(RAW_TEXT, &[0xCC; TEXT_LEN]);
            image.put(GAMUT, &SRGB_GAMUT);
            image.put(SRGB, &SRGB_TRANSFER);
            image
        }

        /// Appends a section with this content.
        pub fn add_section(&mut self, name: &[u8; 8], rva: u32, data: &[u8], flags: u32) {
            let count = self.0[0x86] as usize;
            self.0[0x86] += 1;
            let (entry, offset) = (0x98 + count * 40, self.0.len());
            self.0.extend_from_slice(data);
            self.raw(entry, name);
            for (field, value) in [
                (8, data.len()),
                (12, rva as usize),
                (16, data.len()),
                (20, offset),
                (36, flags as usize),
            ] {
                self.raw(entry + field, &(value as u32).to_le_bytes());
            }
        }

        pub fn raw(&mut self, offset: usize, data: &[u8]) {
            self.0[offset..offset + data.len()].copy_from_slice(data);
        }

        pub fn put(&mut self, rva: u32, data: &[u8]) {
            let offset = if rva >= RDATA_RVA {
                RAW_RDATA + (rva - RDATA_RVA) as usize
            } else {
                RAW_TEXT + (rva - TEXT_RVA) as usize
            };
            self.raw(offset, data);
        }

        /// Writes `opcode` with a displacement to `target`; returns the next RVA.
        fn load(&mut self, rva: u32, opcode: &[u8], target: u32) -> u32 {
            let end = rva + opcode.len() as u32 + 4;
            self.put(rva, opcode);
            self.put(end - 4, &target.wrapping_sub(end).to_le_bytes());
            end
        }

        /// `lea rcx, srgb; lea rdx, gamut`, as Edge does it.
        pub fn edge_site(&mut self, index: u32, gamut: u32) {
            let next = self.load(TEXT_RVA + index * 40, b"\x48\x8D\x0D", SRGB);
            self.load(next, b"\x48\x8D\x15", gamut);
        }

        /// Two `movups` for the transfer function, one for the gamut (Chrome).
        fn chrome_site(&mut self, index: u32, offsets: &[u32]) {
            let mut next = TEXT_RVA + index * 40;
            for offset in offsets {
                next = self.load(next, b"\x0F\x10\x05", SRGB + offset);
            }
            self.load(next, b"\x0F\x10\x15", GAMUT);
        }

        pub fn edge(count: u32) -> Self {
            let mut image = Self::new();
            (0..count).for_each(|index| image.edge_site(index, GAMUT));
            image
        }
    }

    fn target(site: &Site, code: &[u8]) -> u32 {
        let displacement = u32::from_le_bytes(code[code.len() - 4..].try_into().unwrap());
        (site.rva + code.len() as u32).wrapping_add(displacement)
    }

    #[test]
    fn redirects_every_edge_style_load() {
        for count in [16, 77, 150] {
            let plan = analyze(&Image::edge(count).0).unwrap();
            assert_eq!(plan.sites.len(), count as usize);
            assert_eq!((plan.gamut_rva, plan.srgb_rva), (GAMUT, SRGB));
            for site in &plan.sites {
                let patched = site.redirected(plan.slack_rva);
                assert_eq!(patched[..3], site.original[..3]);
                assert_eq!(target(site, &site.original), SRGB);
                assert_eq!(target(site, &patched), plan.slack_rva);
            }
        }
    }

    #[test]
    fn redirects_split_copies_in_either_order() {
        let mut image = Image::new();
        for index in 0..20 {
            let order: &[u32] = if index % 2 == 0 { &[0, 12] } else { &[12, 0] };
            image.chrome_site(index, order);
        }
        let plan = analyze(&image.0).unwrap();
        assert_eq!(plan.sites.len(), 40);
        for site in &plan.sites {
            let patched = site.redirected(plan.slack_rva);
            assert_eq!(target(site, &patched), plan.slack_rva + site.offset);
        }
    }

    #[test]
    fn leaves_partial_copies_and_other_gamuts_alone() {
        let mut image = Image::edge(20);
        image.chrome_site(20, &[0]);
        image.edge_site(21, OTHER_GAMUT);
        let plan = analyze(&image.0).unwrap();
        assert_eq!((plan.sites.len(), plan.unpaired), (20, 2));
    }

    #[test]
    fn gamut_must_be_the_very_next_load() {
        let mut image = Image::edge(20);
        let next = image.load(TEXT_RVA + 20 * 40, b"\x48\x8D\x0D", SRGB);
        let next = image.load(next, b"\x48\x8D\x15", OTHER_GAMUT);
        image.load(next, b"\x48\x8D\x05", GAMUT);
        let plan = analyze(&image.0).unwrap();
        assert_eq!((plan.sites.len(), plan.unpaired), (20, 1));
    }

    #[test]
    fn rejects_unfamiliar_builds() {
        assert!(analyze(&Image::edge(3).0).is_err(), "too few loads");

        let mut image = Image::edge(20);
        (20..40).for_each(|index| image.edge_site(index, OTHER_GAMUT));
        assert!(analyze(&image.0).is_err(), "too many other loads");

        let image = Image::edge(20).0;
        assert!(analyze(&image[..image.len() - 1]).is_err(), "truncated");
        assert!(analyze(b"MZ").is_err(), "not a DLL");
    }

    #[test]
    fn slack_is_outside_the_section_and_keeps_alignment() {
        let plan = analyze(&Image::edge(20).0).unwrap();
        assert!(plan.slack_rva >= RDATA_RVA + RDATA_LEN as u32 + SLACK_GUARD);
        assert!(plan.slack_rva + TRANSFER_LEN as u32 + SLACK_GUARD <= RDATA_RVA + PAGE);
        assert_eq!(plan.slack_rva % 16, SRGB % 16);
    }

    #[test]
    fn pure_gamma_round_trips() {
        for gamma in [1.8, 2.0, 2.2, 2.4] {
            assert_eq!(parse_pure_gamma(&pure_gamma(gamma)), Some(gamma));
        }
        assert_eq!(parse_pure_gamma(&SRGB_TRANSFER), None);
        assert_eq!(parse_pure_gamma(&[0; TRANSFER_LEN]), None);
    }

    #[test]
    fn tells_transfer_functions_from_other_data() {
        let transfer = |numbers: [f32; 7]| -> Transfer {
            let bytes: Vec<u8> = numbers.iter().flat_map(|n| n.to_le_bytes()).collect();
            bytes.try_into().unwrap()
        };
        assert!(is_transfer(&SRGB_TRANSFER));
        assert!(is_transfer(&pure_gamma(2.2)));
        assert!(is_transfer(&pure_gamma(1.0)), "linear");

        // What was found in front of the gamut in a running Edge.
        let tail = [-0.0016759932; 4];
        for g in [-1.9041442, 2.8e19, f32::NAN, 1.1853942] {
            assert!(!is_transfer(&transfer([
                g, tail[0], tail[1], tail[2], tail[3], 0.0, 0.0
            ])));
        }
        assert!(!is_transfer(&[0; TRANSFER_LEN]));
        assert!(!is_transfer(&transfer([
            0.0, 0.0, 0.0, 0.0, 0.0, 6e-44, 1e-44
        ])));
    }

    #[test]
    fn code_ranges_span_both_instructions_of_split_loads() {
        let mut image = Image::new();
        for index in 0..20 {
            image.chrome_site(index, &[0, 12]);
        }
        let plan = analyze(&image.0).unwrap();
        let ranges = plan.code_ranges();
        assert_eq!(ranges.len(), 20);
        // Each Chrome cluster has two 7-byte movups instructions back to back.
        let first = TEXT_RVA;
        assert_eq!(ranges[0], (first, first + 14));
        assert!((ranges[0].0..ranges[0].1).contains(&(first + 7)));
    }
}
