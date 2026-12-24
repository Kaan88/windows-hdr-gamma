//! Applies a [`Plan`] to a loaded module, or takes it back.

use crate::{
    Error, Result,
    analysis::{
        GAMUT_LEN, Plan, SRGB_GAMUT, SRGB_TRANSFER, TRANSFER_LEN, Transfer, parse_pure_gamma,
        pure_gamma,
    },
};

/// Memory of the target process.
pub trait Memory {
    fn read(&self, address: u64, buffer: &mut [u8]) -> Result<()>;
    fn write(&self, address: u64, data: &[u8]) -> Result<()>;

    fn read_vec(&self, address: u64, len: usize) -> Result<Vec<u8>> {
        let mut buffer = vec![0; len];
        self.read(address, &mut buffer)?;
        Ok(buffer)
    }
}

struct Write {
    address: u64,
    old: Vec<u8>,
    new: Vec<u8>,
}

/// Changes that bring a module into the wanted state.
pub struct Changes {
    writes: Vec<Write>,
    /// Curves that already created color spaces may still use.
    pub stale: Vec<Transfer>,
    /// The curve they should use instead.
    pub target: Transfer,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.writes.is_empty()
    }
}

/// Compares the module at `base` with the plan and lists what has to change.
///
/// Nothing is written. The current state is read from the module itself, so
/// this also works on a browser that an earlier run of the app has patched.
/// Fails if any byte is neither original nor ours.
pub fn prepare(
    memory: &impl Memory,
    base: u64,
    plan: &Plan,
    gamma: Option<f32>,
) -> Result<Changes> {
    let at = |rva: u32| base + u64::from(rva);

    if memory.read_vec(at(plan.gamut_rva), GAMUT_LEN)? != SRGB_GAMUT
        || memory.read_vec(at(plan.srgb_rva), TRANSFER_LEN)? != SRGB_TRANSFER
    {
        return Err(Error::Mismatch("color constants".into()));
    }

    let mut slack: Transfer = [0; TRANSFER_LEN];
    memory.read(at(plan.slack_rva), &mut slack)?;
    let unused = slack == [0; TRANSFER_LEN];
    if !unused && parse_pure_gamma(&slack).is_none() {
        return Err(Error::Mismatch("space for the gamma curve".into()));
    }

    let target = gamma.map_or(SRGB_TRANSFER, pure_gamma);
    let mut writes = Vec::new();

    // The curve has to be in place before anything points at it.
    if gamma.is_some() && slack != target {
        writes.push(Write {
            address: at(plan.slack_rva),
            old: slack.to_vec(),
            new: target.to_vec(),
        });
    }

    for site in &plan.sites {
        let current = memory.read_vec(at(site.rva), site.original.len())?;
        let redirected = site.redirected(plan.slack_rva);
        if current != site.original && (unused || current != redirected) {
            return Err(Error::Mismatch(format!(
                "code at {:#X} (is another gamma tool running?)",
                site.rva
            )));
        }
        let wanted = match gamma {
            Some(_) => redirected,
            None => site.original.clone(),
        };
        if current != wanted {
            writes.push(Write {
                address: at(site.rva),
                old: current,
                new: wanted,
            });
        }
    }

    let mut stale = Vec::new();
    if !unused && slack != target {
        stale.push(slack);
    }
    if gamma.is_some() {
        stale.push(SRGB_TRANSFER);
    }

    Ok(Changes {
        writes,
        stale,
        target,
    })
}

/// The curve the module at `base` uses now; `None` is the original one.
/// Nothing is written.
pub fn current(memory: &impl Memory, base: u64, plan: &Plan) -> Result<Option<f32>> {
    if prepare(memory, base, plan, None)?.is_empty() {
        return Ok(None);
    }

    let mut slack: Transfer = [0; TRANSFER_LEN];
    memory.read(base + u64::from(plan.slack_rva), &mut slack)?;
    match parse_pure_gamma(&slack) {
        Some(gamma) if prepare(memory, base, plan, Some(gamma))?.is_empty() => Ok(Some(gamma)),
        _ => Err(Error::Mismatch("partly changed code".into())),
    }
}

/// Writes the changes. On failure everything already written is taken back.
pub fn commit(memory: &impl Memory, changes: &Changes) -> Result<()> {
    for (done, write) in changes.writes.iter().enumerate() {
        let result = memory.write(write.address, &write.new).and_then(|()| {
            if memory.read_vec(write.address, write.new.len())? == write.new {
                Ok(())
            } else {
                Err(Error::Mismatch("written bytes".into()))
            }
        });

        if let Err(error) = result {
            for write in changes.writes[..=done].iter().rev() {
                if let Err(e) = memory.write(write.address, &write.old) {
                    tracing::error!("Rollback at {:#X} failed: {e}", write.address);
                }
            }
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;
    use crate::analysis::{Site, analyze, tests::Image};

    const BASE: u64 = 0x7FF0_0000_0000;

    struct Fake {
        bytes: RefCell<Vec<u8>>,
        writes_left: Cell<usize>,
    }

    impl Fake {
        /// Lays the sections out the way the Windows loader does.
        fn load(image: &[u8]) -> Self {
            let mut bytes = vec![0; 0x4000];
            bytes[0x1000..0x3000].copy_from_slice(&image[0x400..0x2400]);
            bytes[0x3000..0x3400].copy_from_slice(&image[0x2400..0x2800]);
            Fake {
                bytes: RefCell::new(bytes),
                writes_left: Cell::new(usize::MAX),
            }
        }

        fn site(&self, site: &Site) -> Vec<u8> {
            self.read_vec(BASE + u64::from(site.rva), site.original.len())
                .unwrap()
        }
    }

    impl Memory for Fake {
        fn read(&self, address: u64, buffer: &mut [u8]) -> Result<()> {
            let start = (address - BASE) as usize;
            buffer.copy_from_slice(&self.bytes.borrow()[start..start + buffer.len()]);
            Ok(())
        }

        fn write(&self, address: u64, data: &[u8]) -> Result<()> {
            // Fails once, so that the rollback itself can succeed.
            let left = self.writes_left.get();
            self.writes_left.set(left.wrapping_sub(1));
            if left == 0 {
                return Err(Error::Mismatch("simulated failure".into()));
            }
            let start = (address - BASE) as usize;
            self.bytes.borrow_mut()[start..start + data.len()].copy_from_slice(data);
            Ok(())
        }
    }

    fn setup() -> (Fake, Plan) {
        let image = Image::edge(20);
        (Fake::load(&image.0), analyze(&image.0).unwrap())
    }

    fn apply(memory: &Fake, plan: &Plan, gamma: Option<f32>) -> Result<Changes> {
        let changes = prepare(memory, BASE, plan, gamma)?;
        commit(memory, &changes)?;
        Ok(changes)
    }

    #[test]
    fn applies_switches_and_restores() {
        let (memory, plan) = setup();
        let pristine = memory.bytes.borrow().clone();

        assert_eq!(current(&memory, BASE, &plan).unwrap(), None);

        let changes = apply(&memory, &plan, Some(2.2)).unwrap();
        assert_eq!(changes.writes.len(), 21);
        assert_eq!(changes.stale, [SRGB_TRANSFER]);
        for site in &plan.sites {
            assert_eq!(memory.site(site), site.redirected(plan.slack_rva));
        }
        assert_eq!(current(&memory, BASE, &plan).unwrap(), Some(2.2));

        // Half-way between two states is reported, not guessed.
        let site = &plan.sites[3];
        let address = BASE + u64::from(site.rva);
        memory.write(address, &site.original).unwrap();
        assert!(current(&memory, BASE, &plan).is_err());
        memory
            .write(address, &site.redirected(plan.slack_rva))
            .unwrap();

        let changes = apply(&memory, &plan, Some(2.4)).unwrap();
        assert_eq!(changes.writes.len(), 1, "only the curve changes");
        assert_eq!(changes.stale, [pure_gamma(2.2), SRGB_TRANSFER]);
        assert!(prepare(&memory, BASE, &plan, Some(2.4)).unwrap().is_empty());

        let changes = apply(&memory, &plan, None).unwrap();
        assert_eq!(changes.stale, [pure_gamma(2.4)]);
        assert_eq!(changes.target, SRGB_TRANSFER);
        let code = 0x1000..0x3000;
        assert_eq!(memory.bytes.borrow()[code.clone()], pristine[code]);
        assert!(prepare(&memory, BASE, &plan, None).unwrap().is_empty());
        assert_eq!(current(&memory, BASE, &plan).unwrap(), None);
    }

    #[test]
    fn the_curve_is_written_before_the_code() {
        let (memory, plan) = setup();
        let changes = prepare(&memory, BASE, &plan, Some(2.2)).unwrap();
        assert_eq!(changes.writes[0].address, BASE + u64::from(plan.slack_rva));
    }

    #[test]
    fn a_failed_write_leaves_the_module_untouched() {
        let (memory, plan) = setup();
        let pristine = memory.bytes.borrow().clone();
        for failing in [0, 1, 7, 20] {
            memory.writes_left.set(failing);
            assert!(apply(&memory, &plan, Some(2.2)).is_err());
            assert_eq!(*memory.bytes.borrow(), pristine);
        }
    }

    #[test]
    fn refuses_unknown_bytes() {
        let (memory, plan) = setup();
        let before = memory.bytes.borrow().clone();

        memory.bytes.borrow_mut()[plan.sites[5].rva as usize + 4] ^= 1;
        assert!(prepare(&memory, BASE, &plan, Some(2.2)).is_err());
        *memory.bytes.borrow_mut() = before.clone();

        memory.bytes.borrow_mut()[plan.slack_rva as usize] = 1;
        assert!(prepare(&memory, BASE, &plan, Some(2.2)).is_err());
        *memory.bytes.borrow_mut() = before;

        memory.bytes.borrow_mut()[plan.srgb_rva as usize] ^= 1;
        assert!(prepare(&memory, BASE, &plan, Some(2.2)).is_err());
    }
}
