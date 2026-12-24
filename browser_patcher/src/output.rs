//! Read-only analysis for the second half of the correction: sending plain
//! SDR pages out on the HDR path of the browser.
//!
//! With HDR enabled, Chromium gives Windows an sRGB picture as long as a page
//! has no HDR or wide gamut content, and switches to its own HDR output
//! (scRGB) when it has. The sRGB picture is converted by DWM, or by the GPU
//! when the window is shown through Multi-Plane Overlay, which no patch of
//! DWM can reach. If the browser always uses its own HDR output, its curve
//! (see `analysis`) is the only one that is ever applied.
//!
//! `gfx::DisplayColorSpaces::SetOutputColorSpaceAndFormat` is a tiny leaf
//! function. The browser process calls it only for displays with HDR, once
//! per kind of content: wide gamut and HDR. A detour at its entry repeats
//! every call for wide gamut content for SDR content first, with the same
//! color space and format. Without HDR the function is not called, so nothing
//! changes then.
//!
//! Based on the output detour of Browser Gamma Fix
//! (<https://github.com/mrsaliericz/browser-gamma-fix>, MIT).

use std::collections::{HashMap, HashSet};

use memchr::{memchr2_iter, memmem};

use crate::{
    Error, Result,
    analysis::{Section, text_section},
};

/// The first instructions of the helper, which the jump to the stub replaces:
/// `push rsi; push rdi; mov rax, rcx`.
pub const PROLOGUE: [u8; 5] = [0x56, 0x57, 0x48, 0x89, 0xC8];
/// The prologue followed by `cmp dl, 2`.
const ENTRY_SIGNATURE: [u8; 8] = [0x56, 0x57, 0x48, 0x89, 0xC8, 0x80, 0xFA, 0x02];
/// More direct calls than this mean it is not the helper of ScreenWin.
const MAX_HELPER_CALLS: usize = 32;
/// Padding gaps shorter than this are not used.
const MIN_CAVE: u32 = 16;
const MAX_CAVES: usize = 8;
const JUMP_LEN: u32 = 5;
const INT3: u8 = 0xCC;

/// Everything needed to change one build of a browser DLL.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputPlan {
    pub helper_rva: u32,
    /// The instructions of the helper behind its prologue, with the jumps
    /// that join its blocks. They have to be the same in the process.
    pub checks: Vec<(u32, Vec<u8>)>,
    /// The stub in execution order, in padding between functions.
    pub stub: Vec<(u32, Vec<u8>)>,
    /// The jump to the stub that replaces the prologue.
    pub hook: [u8; 5],
}

impl OutputPlan {
    /// Code that no thread may be executing while it is changed: the helper
    /// and the stub.
    ///
    /// The stub calls the helper, so a thread anywhere in the helper may be
    /// about to return into the stub.
    pub fn code_ranges(&self) -> Vec<(u32, u32)> {
        let helper = [(self.helper_rva, self.helper_rva + PROLOGUE.len() as u32)];
        let parts = self.checks.iter().chain(&self.stub);
        helper
            .into_iter()
            .chain(parts.map(|(rva, bytes)| (*rva, rva + bytes.len() as u32)))
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Label {
    Entry,
    Usage,
    Hdr,
    Wcg,
    Store,
    Trap,
}

enum Step {
    /// One instruction, in any of these encodings.
    Is(&'static [&'static [u8]]),
    Je(Label),
    Jne(Label),
    Jmp(Label),
    /// Execution goes on at this label.
    Then(Label),
}

const MOVZX_EDX_R8B: Step = Step::Is(&[&[0x41, 0x0F, 0xB6, 0xD0]]);

/// The helper as a graph of exact instructions. Compilers place its blocks
/// apart and join them with jumps, so only the instructions themselves are
/// compared, not where they are.
fn block(label: Label) -> &'static [Step] {
    use Step::*;
    match label {
        Label::Entry => &[
            Is(&[&[0x56]]),             // push rsi
            Is(&[&[0x57]]),             // push rdi
            Is(&[&[0x48, 0x89, 0xC8]]), // mov rax, rcx
            Is(&[&[0x80, 0xFA, 0x02]]), // cmp dl, 2
            Je(Label::Hdr),
            Then(Label::Usage),
        ],
        Label::Usage => &[
            Is(&[&[0x0F, 0xB6, 0xCA]]), // movzx ecx, dl
            Is(&[&[0x83, 0xF9, 0x01]]), // cmp ecx, 1
            Je(Label::Wcg),
            Is(&[&[0x85, 0xC9]]), // test ecx, ecx
            Jne(Label::Trap),
            MOVZX_EDX_R8B,
            Jmp(Label::Store),
        ],
        Label::Hdr => &[
            MOVZX_EDX_R8B,
            Is(&[&[0x48, 0x83, 0xCA, 0x04]]), // or rdx, 4
            Jmp(Label::Store),
        ],
        Label::Wcg => &[
            MOVZX_EDX_R8B,
            Is(&[&[0x48, 0x83, 0xCA, 0x02]]), // or rdx, 2
            Then(Label::Store),
        ],
        Label::Store => &[
            Is(&[&[0x4C, 0x8B, 0x44, 0x24, 0x38]]), // mov r8, [rsp + 38h]
            Is(&[&[0x89, 0xD1], &[0x8B, 0xCA]]),    // mov ecx, edx
            Is(&[&[0xC1, 0xE1, 0x06]]),             // shl ecx, 6
            Is(&[&[0x8D, 0x3C, 0x91]]),             // lea edi, [rcx + rdx*4]
            Is(&[&[0x48, 0x01, 0xC7], &[0x48, 0x03, 0xF8]]), // add rdi, rax
            Is(&[&[0xB9, 0x11, 0x00, 0x00, 0x00]]), // mov ecx, 11h
            Is(&[&[0x4C, 0x89, 0xCE], &[0x49, 0x8B, 0xF1]]), // mov rsi, r9
            Is(&[&[0xF3, 0xA5]]),                   // rep movsd
            Is(&[&[0x4C, 0x89, 0x84, 0xD0, 0x98, 0x01, 0x00, 0x00]]), // mov [rax + rdx*8 + 198h], r8
            Is(&[&[0x5F]]),                                           // pop rdi
            Is(&[&[0x5E]]),                                           // pop rsi
            Is(&[&[0xC3]]),                                           // ret
        ],
        Label::Trap => &[],
    }
}

/// Code of the `.text` section, addressed by RVA.
struct Code<'a> {
    text: &'a [u8],
    rva: u32,
}

impl Code<'_> {
    fn at(&self, rva: u32) -> &[u8] {
        let offset = rva.wrapping_sub(self.rva) as usize;
        self.text.get(offset..).unwrap_or_default()
    }

    /// Target and length of the jump at `rva` that has these opcodes.
    fn jump(&self, rva: u32, short: u8, near: &[u8]) -> Option<(u32, u32)> {
        let code = self.at(rva);
        if code.first() == Some(&short) {
            let distance = i32::from(*code.get(1)? as i8);
            return Some((rva.wrapping_add(2).wrapping_add_signed(distance), 2));
        }
        let distance = code.strip_prefix(near)?.get(..4)?;
        let distance = i32::from_le_bytes(distance.try_into().ok()?);
        let len = near.len() as u32 + 4;
        Some((rva.wrapping_add(len).wrapping_add_signed(distance), len))
    }

    fn jmp(&self, rva: u32) -> Option<(u32, u32)> {
        self.jump(rva, 0xEB, &[0xE9])
    }

    fn bytes(&self, rva: u32, len: u32) -> Vec<u8> {
        self.at(rva)[..len as usize].to_vec()
    }
}

/// The instructions of the helper that starts at `entry`, or `None` if
/// anything differs from the model.
fn match_helper(code: &Code, entry: u32) -> Option<Vec<(u32, Vec<u8>)>> {
    let mut labels = HashMap::from([(Label::Entry, entry)]);
    let mut pending = vec![Label::Entry];
    let mut verified = HashSet::new();
    let mut runs = Vec::new();

    while let Some(label) = pending.pop() {
        if !verified.insert(label) {
            continue;
        }
        let mut rva = labels[&label];

        if label == Label::Trap {
            // int3, ud2 or ud1; Clang writes ud1 with an address size prefix.
            match code.at(rva) {
                [INT3, ..] | [0x0F, 0x0B | 0xB9, ..] | [0x67, 0x0F, 0xB9, ..] => continue,
                _ => return None,
            }
        }

        for step in block(label) {
            // Jumps that only join two places are not part of the model, but
            // they are code of the helper that a thread can be at.
            if !matches!(step, Step::Jmp(_)) {
                let mut hops = 0;
                while let Some((target, len)) = code.jmp(rva) {
                    hops += 1;
                    if hops > 4 {
                        return None;
                    }
                    runs.push((rva, code.bytes(rva, len)));
                    rva = target;
                }
            }

            let mut bind = |label: Label, rva: u32| {
                let known = *labels.entry(label).or_insert_with(|| {
                    pending.push(label);
                    rva
                });
                (known == rva).then_some(())
            };

            let len = match step {
                Step::Then(next) => {
                    bind(*next, rva)?;
                    break;
                }
                Step::Is(encodings) => encodings
                    .iter()
                    .find(|encoding| code.at(rva).starts_with(encoding))?
                    .len() as u32,
                Step::Je(target) | Step::Jne(target) | Step::Jmp(target) => {
                    let (to, len) = match step {
                        Step::Je(_) => code.jump(rva, 0x74, &[0x0F, 0x84]),
                        Step::Jne(_) => code.jump(rva, 0x75, &[0x0F, 0x85]),
                        _ => code.jmp(rva),
                    }?;
                    bind(*target, to)?;
                    len
                }
            };
            runs.push((rva, code.bytes(rva, len)));
            rva += len;
        }
    }

    (labels.len() == 6).then_some(runs)
}

/// Number of direct calls of, and jumps to, the function at `target`.
fn count_calls(code: &Code, target: u32) -> usize {
    memchr2_iter(0xE8, 0xE9, code.text)
        .filter(|&at| {
            let Some(distance) = code.text.get(at + 1..at + 5) else {
                return false;
            };
            let distance = u32::from_le_bytes(distance.try_into().unwrap());
            (code.rva + at as u32 + JUMP_LEN).wrapping_add(distance) == target
        })
        .count()
}

/// Gaps between functions that hold nothing but INT3 padding, as (RVA, size).
///
/// `.pdata` lists every function that is not a leaf. A gap between two of
/// them that is all padding cannot hold a leaf function or data. One byte of
/// padding is left on each side.
fn padding_caves(sections: &[Section<'_>], text: &Section<'_>) -> Result<Vec<(u32, u32)>> {
    let pdata = sections
        .iter()
        .find(|section| section.name == b".pdata")
        .ok_or_else(|| Error::unsupported("no function table (.pdata)"))?;

    let len = (text.virtual_size as usize).min(text.raw.len());
    let limit = text.rva + len as u32;

    let mut functions: Vec<(u32, u32)> = pdata
        .raw
        .as_chunks::<12>()
        .0
        .iter()
        .map(|entry| {
            let field = |at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().unwrap());
            (field(0), field(4))
        })
        .filter(|&(start, end)| text.rva <= start && start < end && end <= limit)
        .collect();
    functions.sort_unstable();

    let mut caves = Vec::new();
    let mut covered = functions.first().map_or(0, |first| first.1);
    for &(start, end) in functions.iter().skip(1) {
        if start > covered && start - covered >= MIN_CAVE + 2 {
            let gap = &text.raw[(covered - text.rva) as usize..(start - text.rva) as usize];
            if gap.iter().all(|&byte| byte == INT3) {
                caves.push((covered + 1, start - covered - 2));
            }
        }
        covered = covered.max(end);
    }
    Ok(caves)
}

enum Op {
    Raw(&'static [u8]),
    /// `jne original`: every other usage goes straight on.
    JneOriginal,
    /// `call original`: runs the helper once more; its `ret` comes back.
    CallOriginal,
    /// Here starts the copy of the prologue.
    Original,
    /// `jmp` behind the prologue of the helper.
    Resume,
    /// `jmp` to the next cave.
    Link,
}

impl Op {
    fn len(&self) -> u32 {
        match self {
            Op::Raw(bytes) => bytes.len() as u32,
            Op::JneOriginal => 6,
            Op::CallOriginal | Op::Resume | Op::Link => JUMP_LEN,
            Op::Original => 0,
        }
    }
}

/// On entry: rcx = this, dl = usage (0 SDR, 1 wide gamut, 2 HDR),
/// r8b = needs alpha, r9 = color space, [rsp + 28h] = buffer format.
///
/// For wide gamut the helper first runs for SDR with the same arguments. It
/// only writes to its object, keeps rsi and rdi, and does not use its shadow
/// space.
const STUB: [Op; 18] = [
    Op::Raw(&[0x80, 0xFA, 0x01]), // cmp dl, 1
    Op::JneOriginal,
    Op::Raw(&[0x51]),                         // push rcx
    Op::Raw(&[0x41, 0x50]),                   // push r8
    Op::Raw(&[0x41, 0x51]),                   // push r9
    Op::Raw(&[0x48, 0x83, 0xEC, 0x30]),       // sub rsp, 30h (keeps the alignment)
    Op::Raw(&[0x48, 0x8B, 0x44, 0x24, 0x70]), // mov rax, [rsp + 70h] (fifth argument)
    Op::Raw(&[0x48, 0x89, 0x44, 0x24, 0x20]), // mov [rsp + 20h], rax
    Op::Raw(&[0x31, 0xD2]),                   // xor edx, edx (usage = SDR)
    Op::CallOriginal,
    Op::Raw(&[0x48, 0x83, 0xC4, 0x30]), // add rsp, 30h
    Op::Raw(&[0x41, 0x59]),             // pop r9
    Op::Raw(&[0x41, 0x58]),             // pop r8
    Op::Raw(&[0x59]),                   // pop rcx
    Op::Raw(&[0xB2, 0x01]),             // mov dl, 1 (the usage of the caller)
    Op::Original,
    Op::Raw(&PROLOGUE),
    Op::Resume,
];

fn rel32(from: u32, len: u32, target: u32) -> [u8; 4] {
    target.wrapping_sub(from + len).to_le_bytes()
}

/// Lays the stub out over the caves, as (RVA, bytes) in execution order.
///
/// Instructions are never split. A cave that cannot hold the next one ends
/// with a jump to the next cave. `None` if the caves are too small.
fn build_stub(caves: &[(u32, u32)], helper_rva: u32) -> Option<Vec<(u32, Vec<u8>)>> {
    let mut placed: Vec<(usize, u32, &Op)> = Vec::new();
    let mut original = None;
    let mut is_original = false;
    let (mut chunk, mut offset) = (0, 0);

    for op in &STUB {
        if let Op::Original = op {
            is_original = true;
            continue;
        }
        let reserve = match op {
            Op::Resume => 0,
            _ => JUMP_LEN,
        };
        while offset + op.len() + reserve > caves.get(chunk)?.1 {
            placed.push((chunk, offset, &Op::Link));
            (chunk, offset) = (chunk + 1, 0);
        }
        if std::mem::take(&mut is_original) {
            original = Some(caves[chunk].0 + offset);
        }
        placed.push((chunk, offset, op));
        offset += op.len();
    }

    let original = original?;
    let mut chunks: Vec<(u32, Vec<u8>)> = caves[..=chunk]
        .iter()
        .map(|(rva, _)| (*rva, Vec::new()))
        .collect();

    for (chunk, offset, op) in placed {
        let rva = caves[chunk].0 + offset;
        let next = caves.get(chunk + 1).map(|cave| cave.0);
        let bytes = &mut chunks[chunk].1;
        match op {
            Op::Raw(raw) => bytes.extend_from_slice(raw),
            Op::JneOriginal => {
                bytes.extend_from_slice(&[0x0F, 0x85]);
                bytes.extend_from_slice(&rel32(rva, 6, original));
            }
            Op::CallOriginal => {
                bytes.push(0xE8);
                bytes.extend_from_slice(&rel32(rva, JUMP_LEN, original));
            }
            Op::Resume => {
                bytes.push(0xE9);
                bytes.extend_from_slice(&rel32(rva, JUMP_LEN, helper_rva + PROLOGUE.len() as u32));
            }
            Op::Link => {
                bytes.push(0xE9);
                bytes.extend_from_slice(&rel32(rva, JUMP_LEN, next?));
            }
            Op::Original => (),
        }
    }
    Some(chunks)
}

/// Finds the helper and room for its detour in the sections of a DLL file.
pub(crate) fn analyze(sections: &[Section<'_>]) -> Result<OutputPlan> {
    let text = text_section(sections)?;
    let code = Code {
        text: text.raw,
        rva: text.rva,
    };

    let mut helpers = memmem::find_iter(text.raw, &ENTRY_SIGNATURE).filter_map(|offset| {
        let entry = text.rva + offset as u32;
        Some((entry, match_helper(&code, entry)?))
    });
    let (Some((helper_rva, runs)), None) = (helpers.next(), helpers.next()) else {
        return Err(Error::unsupported("no single output helper"));
    };

    let calls = count_calls(&code, helper_rva);
    if !(1..=MAX_HELPER_CALLS).contains(&calls) {
        return Err(Error::Unsupported(format!(
            "{calls} calls of the output helper"
        )));
    }

    // Close to the helper is ordinary code like the helper itself.
    let mut caves = padding_caves(sections, text)?;
    caves.sort_unstable_by_key(|cave| (cave.0.abs_diff(helper_rva), cave.0));
    caves.truncate(MAX_CAVES);

    let stub = (1..=caves.len())
        .find_map(|count| build_stub(&caves[..count], helper_rva))
        .ok_or_else(|| Error::unsupported("no room for the output detour"))?;

    let hook_target = stub[0].0;
    let mut hook = [0xE9, 0, 0, 0, 0];
    hook[1..].copy_from_slice(&rel32(helper_rva, JUMP_LEN, hook_target));

    let behind_prologue = helper_rva + PROLOGUE.len() as u32;
    Ok(OutputPlan {
        helper_rva,
        checks: runs
            .into_iter()
            .filter(|(rva, _)| !(helper_rva..behind_prologue).contains(rva))
            .collect(),
        stub,
        hook,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::analysis::{parse_sections, tests::Image};

    /// The helper as one piece, as most builds have it.
    pub const HELPER: [u8; 83] = [
        0x56, 0x57, 0x48, 0x89, 0xC8, 0x80, 0xFA, 0x02, 0x74, 0x12, 0x0F, 0xB6, 0xCA, 0x83, 0xF9,
        0x01, 0x74, 0x14, 0x85, 0xC9, 0x75, 0x3D, 0x41, 0x0F, 0xB6, 0xD0, 0xEB, 0x12, 0x41, 0x0F,
        0xB6, 0xD0, 0x48, 0x83, 0xCA, 0x04, 0xEB, 0x08, 0x41, 0x0F, 0xB6, 0xD0, 0x48, 0x83, 0xCA,
        0x02, 0x4C, 0x8B, 0x44, 0x24, 0x38, 0x89, 0xD1, 0xC1, 0xE1, 0x06, 0x8D, 0x3C, 0x91, 0x48,
        0x01, 0xC7, 0xB9, 0x11, 0x00, 0x00, 0x00, 0x4C, 0x89, 0xCE, 0xF3, 0xA5, 0x4C, 0x89, 0x84,
        0xD0, 0x98, 0x01, 0x00, 0x00, 0x5F, 0x5E, 0xC3,
    ];

    pub const HELPER_RVA: u32 = 0x1800;
    /// `jne` of the helper goes here, to an `ud2`.
    const TRAP_RVA: u32 = HELPER_RVA + 22 + 0x3D;
    const CALLER_RVA: u32 = 0x1900;
    /// Here ends the function with the call, and the first gap starts.
    pub const CAVE_RVA: u32 = 0x1A00;

    /// An image with the helper, one call of it and padding gaps of the
    /// given sizes, each between two functions.
    pub fn image(gaps: &[u32]) -> Image {
        let mut image = Image::edge(20);
        image.put(HELPER_RVA, &HELPER);
        image.put(TRAP_RVA, &[0x0F, 0x0B]);
        image.put(CALLER_RVA, &[0xE8]);
        image.put(CALLER_RVA + 1, &rel32(CALLER_RVA, 5, HELPER_RVA));

        let mut functions = vec![(TRAP_RVA + 2, CAVE_RVA)];
        let mut at = CAVE_RVA;
        for gap in gaps {
            at += gap;
            image.put(at, &[0x90; 8]);
            functions.push((at, at + 8));
            at += 8;
        }

        let pdata: Vec<u8> = functions
            .iter()
            .flat_map(|(start, end)| [*start, *end, 0])
            .flat_map(u32::to_le_bytes)
            .collect();
        image.add_section(b".pdata\0\0", 0x5000, &pdata, 0x4000_0040);
        image
    }

    fn plan(image: &Image) -> Result<OutputPlan> {
        analyze(&parse_sections(&image.0)?)
    }

    /// Follows the stub from its entry and returns the instructions that run
    /// for this usage, with jumps and calls resolved.
    fn run(plan: &OutputPlan, usage: u8) -> Vec<String> {
        let memory: HashMap<u32, u8> = plan
            .stub
            .iter()
            .flat_map(|(rva, bytes)| (*rva..).zip(bytes.iter().copied()))
            .collect();
        let byte = |rva: u32| *memory.get(&rva).expect("execution left the stub");
        // Target of a jump whose distance is stored at `rva`.
        let target = |rva: u32| {
            let distance = [byte(rva), byte(rva + 1), byte(rva + 2), byte(rva + 3)];
            (rva + 4).wrapping_add(u32::from_le_bytes(distance))
        };
        let starts =
            |rva: u32, bytes: &[u8]| (rva..).zip(bytes).all(|(at, b)| memory.get(&at) == Some(b));

        let behind = plan.helper_rva + 5;
        let mut trace = Vec::new();
        let mut returns = Vec::new();
        let mut rva = plan.stub[0].0;
        let mut dl = usage;
        loop {
            if rva == behind {
                trace.push(format!("helper({dl})"));
                match returns.pop() {
                    Some(back) => rva = back,
                    None => return trace,
                }
                continue;
            }
            let known: &[(&[u8], &str)] = &[
                (&[0x80, 0xFA, 0x01], "cmp"),
                (&[0x51], "push rcx"),
                (&[0x41, 0x50], "push r8"),
                (&[0x41, 0x51], "push r9"),
                (&[0x48, 0x83, 0xEC, 0x30], "sub"),
                (&[0x48, 0x8B, 0x44, 0x24, 0x70], "load"),
                (&[0x48, 0x89, 0x44, 0x24, 0x20], "store"),
                (&[0x31, 0xD2], "usage 0"),
                (&[0x48, 0x83, 0xC4, 0x30], "add"),
                (&[0x41, 0x59], "pop r9"),
                (&[0x41, 0x58], "pop r8"),
                (&[0x59], "pop rcx"),
                (&[0xB2, 0x01], "usage 1"),
                (&PROLOGUE, "prologue"),
            ];
            if let Some((bytes, name)) = known.iter().find(|(bytes, _)| starts(rva, bytes)) {
                match *name {
                    "usage 0" => dl = 0,
                    "usage 1" => dl = 1,
                    _ => (),
                }
                trace.push(name.to_string());
                rva += bytes.len() as u32;
            } else if starts(rva, &[0x0F, 0x85]) {
                rva = if dl != 1 { target(rva + 2) } else { rva + 6 };
            } else if byte(rva) == 0xE8 {
                returns.push(rva + 5);
                rva = target(rva + 1);
            } else if byte(rva) == 0xE9 {
                rva = target(rva + 1);
            } else {
                panic!("unknown instruction at {rva:#X}");
            }
        }
    }

    const REPEATED: [&str; 16] = [
        "cmp",
        "push rcx",
        "push r8",
        "push r9",
        "sub",
        "load",
        "store",
        "usage 0",
        "prologue",
        "helper(0)",
        "add",
        "pop r9",
        "pop r8",
        "pop rcx",
        "usage 1",
        "prologue",
    ];

    #[test]
    fn finds_the_helper_and_a_cave() {
        let plan = plan(&image(&[64])).unwrap();
        assert_eq!(plan.helper_rva, HELPER_RVA);
        assert_eq!(plan.stub.len(), 1);
        assert_eq!(plan.stub[0].0, CAVE_RVA + 1, "one byte of padding stays");
        assert!(plan.stub[0].1.len() <= 62);

        // Everything behind the prologue is checked, in one piece or more.
        let checked: usize = plan.checks.iter().map(|(_, bytes)| bytes.len()).sum();
        assert_eq!(checked, HELPER.len() - PROLOGUE.len());
        for (rva, bytes) in &plan.checks {
            let at = (rva - HELPER_RVA) as usize;
            assert_eq!(HELPER[at..at + bytes.len()], bytes[..]);
        }

        assert_eq!(plan.hook[0], 0xE9);
        let distance = u32::from_le_bytes(plan.hook[1..].try_into().unwrap());
        assert_eq!((HELPER_RVA + 5).wrapping_add(distance), plan.stub[0].0);
    }

    #[test]
    fn the_stub_repeats_wide_gamut_calls_for_sdr() {
        let plan = plan(&image(&[64])).unwrap();
        let mut repeated: Vec<String> = REPEATED.iter().map(|s| s.to_string()).collect();
        repeated.push("helper(1)".into());
        assert_eq!(run(&plan, 1), repeated);

        for usage in [0, 2] {
            let expected = ["cmp", "prologue", &format!("helper({usage})")];
            assert_eq!(run(&plan, usage), expected);
        }
    }

    #[test]
    fn the_stub_can_be_spread_over_small_caves() {
        let plan = plan(&image(&[18, 18, 18, 18, 18, 18])).unwrap();
        assert!(plan.stub.len() > 2);
        for (_, bytes) in &plan.stub {
            assert!(bytes.len() <= 16);
        }
        assert_eq!(run(&plan, 1).last().unwrap(), "helper(1)");
        assert_eq!(run(&plan, 1).len(), 17);
        assert_eq!(run(&plan, 2).len(), 3);
    }

    #[test]
    fn follows_a_helper_that_is_split_into_blocks() {
        // The prologue jumps to the rest, which lies somewhere else.
        let mut image = image(&[64]);
        let body = 0x1C00;
        image.put(HELPER_RVA, &[INT3; HELPER.len()]);
        image.put(HELPER_RVA, &HELPER[..8]);
        image.put(HELPER_RVA + 8, &[0x0F, 0x84]); // je hdr, now a near jump
        image.put(HELPER_RVA + 10, &rel32(HELPER_RVA + 10, 4, body + 28 - 10));
        image.put(HELPER_RVA + 14, &[0xE9]);
        image.put(HELPER_RVA + 15, &rel32(HELPER_RVA + 15, 4, body));
        image.put(body, &HELPER[10..]);
        // The `jne` to the trap keeps its distance. This is the trap of Clang.
        image.put(body + 12 + 0x3D, &[0x67, 0x0F, 0xB9, 0x40, 0x0B]);

        let plan = plan(&image).unwrap();
        assert_eq!(plan.helper_rva, HELPER_RVA);
        assert!(plan.checks.iter().any(|(rva, _)| *rva >= body));

        // No thread may be anywhere in the helper while the detour changes,
        // also not at the jump that joins its two pieces.
        let ranges = plan.code_ranges();
        let covered = |rva: u32| {
            ranges
                .iter()
                .any(|(start, end)| (*start..*end).contains(&rva))
        };
        assert!((HELPER_RVA..HELPER_RVA + 19).all(covered));
        assert!((body..body + HELPER.len() as u32 - 10).all(covered));
        assert!(!covered(HELPER_RVA + 19) && !covered(body - 1));
        let join = (HELPER_RVA + 14, image_bytes(&image, HELPER_RVA + 14, 5));
        assert!(plan.checks.contains(&join));
    }

    fn image_bytes(image: &Image, rva: u32, len: usize) -> Vec<u8> {
        let sections = parse_sections(&image.0).unwrap();
        let text = text_section(&sections).unwrap();
        let at = (rva - text.rva) as usize;
        text.raw[at..at + len].to_vec()
    }

    #[test]
    fn rejects_what_it_does_not_know() {
        let changed = |at: u32, byte: u8| {
            let mut image = image(&[64]);
            image.put(HELPER_RVA + at, &[byte]);
            plan(&image)
        };
        assert!(
            changed(63, 0x12).is_err(),
            "another size of the color space"
        );
        assert!(changed(82, 0x90).is_err(), "no return");
        assert!(changed(83, 0x90).is_err(), "no trap for other usages");
        assert!(plan(&image(&[10])).is_err(), "no cave");

        let mut twice = image(&[64]);
        twice.put(0x1D00, &HELPER);
        twice.put(0x1D00 + 22 + 0x3D, &[0x0F, 0x0B]);
        assert!(plan(&twice).is_err(), "two helpers");

        let mut uncalled = image(&[64]);
        uncalled.put(CALLER_RVA, &[0x90; 5]);
        assert!(plan(&uncalled).is_err(), "nothing calls it");

        let mut used = image(&[64]);
        used.put(CAVE_RVA + 20, &[0x90]);
        assert!(plan(&used).is_err(), "the gap is not padding");
    }
}
