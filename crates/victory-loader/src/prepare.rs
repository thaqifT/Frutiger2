//! Turns a title's image into something the Windows loader maps but does
//! not run. Pure byte manipulation, so it is testable on any host.

use victory_pe::layout::{self, dir, dll_flags, file_flags};
use victory_pe::{ImageInfo, PeError};

#[derive(Debug, thiserror::Error)]
pub enum PrepareError {
    #[error(transparent)]
    Pe(#[from] PeError),
    #[error("cannot patch image: {0}")]
    Patch(&'static str),
}

/// A patched copy of an image plus everything we need from the original.
#[derive(Debug, Clone)]
pub struct PreparedImage {
    /// Parsed from the *original* bytes: imports, TLS callbacks and entry
    /// point as the title expects them.
    pub info: ImageInfo,
    /// The patched bytes to hand to the Windows loader.
    pub bytes: Vec<u8>,
    /// BLAKE3 of the original bytes: identifies the exact build.
    pub original_hash: blake3::Hash,
    /// Whether the title's self-kill sites were defused ([`ABORT_SITES`]): how
    /// many of the three landed.
    pub aborts_defused: u8,
}

impl PreparedImage {
    /// File name for the patched copy, unique per original build.
    pub fn file_name(&self) -> String {
        format!("victory-image-{}.dll", &self.original_hash.to_hex()[..16])
    }
}

/// Produces the patched copy. The changes are:
///
/// * `IMAGE_FILE_DLL` set, entry point cleared: the OS maps it like a DLL
///   and calls nothing;
/// * import directory points to its empty terminator and the bound-import
///   directory is cleared: we bind the original slots using `info.imports`;
/// * TLS callback pointer cleared: the OS still allocates static TLS for
///   the image, but callbacks only run when we call them (after binding);
///   its base relocation is made a no-op so the 0 survives a rebase;
/// * `FORCE_INTEGRITY` cleared, checksum zeroed: the copy is unsigned.
pub fn prepare(original: &[u8]) -> Result<PreparedImage, PrepareError> {
    let info = ImageInfo::parse(original)?;
    let mut bytes = original.to_vec();

    let fh = layout::file_header_offset(&bytes).ok_or(PrepareError::Patch("no file header"))?;
    let opt =
        layout::optional_header_offset(&bytes).ok_or(PrepareError::Patch("no optional header"))?;

    let characteristics = info.characteristics | file_flags::DLL;
    write_u16(
        &mut bytes,
        fh + layout::FILE_HEADER_CHARACTERISTICS,
        characteristics,
    )?;
    write_u32(&mut bytes, opt + layout::OPT_ADDRESS_OF_ENTRY_POINT, 0)?;
    write_u32(&mut bytes, opt + layout::OPT_CHECKSUM, 0)?;
    let dll_characteristics = info.dll_characteristics & !dll_flags::FORCE_INTEGRITY;
    write_u16(
        &mut bytes,
        opt + layout::OPT_DLL_CHARACTERISTICS,
        dll_characteristics,
    )?;

    // Windows 10 assigns static TLS to the prepared DLL when its empty
    // import table is present. The parser has already walked one descriptor
    // per module up to the null terminator, regardless of the recorded Size.
    if let Some(at) = layout::data_directory_offset(&bytes, dir::IMPORT) {
        let rva = layout::read_u32(&bytes, at).ok_or(PrepareError::Patch("no import RVA"))?;
        if rva != 0 {
            let terminator = u32::try_from(info.imports.len())
                .ok()
                .and_then(|count| count.checked_mul(IMPORT_DESCRIPTOR_SIZE))
                .and_then(|offset| rva.checked_add(offset))
                .ok_or(PrepareError::Patch("import terminator RVA overflow"))?;
            write_u32(&mut bytes, at, terminator)?;
            write_u32(&mut bytes, at + 4, IMPORT_DESCRIPTOR_SIZE)?;
        }
    }
    if let Some(at) = layout::data_directory_offset(&bytes, dir::BOUND_IMPORT) {
        write(&mut bytes, at, &[0; layout::DATA_DIRECTORY_SIZE])?;
    }

    if let Some(tls) = &info.tls
        && tls.callbacks_va != 0
    {
        let at = info
            .rva_to_file_offset(tls.directory_rva)
            .ok_or(PrepareError::Patch("TLS directory is not file-backed"))?;
        write_u64(
            &mut bytes,
            at as usize + layout::TLS64_ADDRESS_OF_CALLBACKS,
            0,
        )?;
        // The field's base relocation would turn the 0 into `delta` whenever
        // the loader maps the copy away from its preferred base (Wine always
        // does for DYNAMIC_BASE images), and the loader then reads callbacks
        // from there. Make that entry a no-op.
        let field_rva = tls.directory_rva + layout::TLS64_ADDRESS_OF_CALLBACKS as u32;
        for (entry, target) in dir64_relocations(&bytes, &info) {
            if target == field_rva {
                write_u16(&mut bytes, entry, 0)?; // IMAGE_REL_BASED_ABSOLUTE
            }
        }
    }

    // The self-kill sites, last: they read the finished copy and are the only
    // changes made to code rather than to a header field.
    let aborts_defused = if skip_abort_enabled() {
        defuse_aborts(&mut bytes)
    } else {
        0
    };

    Ok(PreparedImage {
        info,
        bytes,
        original_hash: blake3::hash(original),
        aborts_defused,
    })
}

/// Size of an IMAGE_IMPORT_DESCRIPTOR in the PE file.
const IMPORT_DESCRIPTOR_SIZE: u32 = 20;

/// The title's self-kill, in three parts.
///
/// **The watchdog.** `+0x2215a60` is a timer callback: it sleeps a second, then
/// walks 64 slots of up to eight entries each (`+0x6844a20`) and compares each
/// entry's age, scaled, against a deadline of 300 (`+0x6159e20`). An entry past
/// it is reported and the run ends.
///
/// **The reporter.** `+0x23cf620` builds a tag, calls `+0x2215950` to log it,
/// and then writes `0x4d8bd421` to address 0. The store is 11 bytes and is
/// followed by `add rsp, 48h ; ret`, so replacing it with nops makes the
/// reporter *return*.
///
/// **The caller's own store.** `+0x2215c35`, immediately after `call rax`
/// returns, writes 0 to address 0 as well. This one is followed by `int3` at
/// `+0x2215c40`, so nops would land on the breakpoint - that is what turned an
/// earlier attempt at this into a hang. It becomes a jump to `+0x2215c41`,
/// which is the loop's own continue.
///
/// Both stores have to go. Defusing only the reporter returns into the caller's
/// store and dies there instead; defusing only the caller never gets control,
/// because the reporter has already written to address 0.
///
/// That is a smoke alarm, not the fire: it fires when one of the title's own
/// waits has been outstanding far too long, and on this port that wait is a
/// stall in the host's GPU path. Dying there buys nothing - the run is already
/// lost - and it destroys the log that would have named the stall.
/// `VICTORY_DEFUSE_ABORT=0` keeps the title's own behaviour.
///
/// Every site is matched whole and must appear exactly once in the image. A
/// site that is missing or ambiguous is left alone rather than guessed at.
const ABORT_SITES: [&[u8]; 3] = [
    // The watchdog's decision: the feature gate's answer, then the age against
    // the deadline. Only the last two bytes (`jae`) are rewritten.
    &[
        0x84, 0xc0, // test al, al           - the gate's answer
        0x74, 0x06, // je +6                 - 0: the check is off, skip it
        0xc5, 0x78, 0x2e, 0xc7, // vcomiss xmm0, xmm7    - the age against the deadline
        0x73, 0x2e, // jae +0x2e             - past it: report and die
    ],
    // The reporter's kill: `mov dword [0], 4d8bd421h` then `add rsp, 48h ; ret`.
    // All 11 store bytes become nops, so it falls through to its own return.
    &[
        0xc7, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, 0x21, 0xd4, 0x8b, 0x4d, // the store
        0x48, 0x83, 0xc4, 0x48, // add rsp, 48h
        0xc3, // ret
    ],
    // The caller's kill: `mov dword [0], 0` then `int3`.
    &[
        0xc7, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // the store
        0xcc, // int3
    ],
];

/// What replaces a site: where in the site it goes, and the bytes.
fn abort_replacement(index: usize, site: &[u8]) -> Option<(usize, Vec<u8>)> {
    match index {
        // jae -> two nops: fall through to `inc rdi`, the loop's continue.
        // It is the last instruction of the pattern, so it goes at the end.
        0 => Some((site.len() - 2, vec![0x90, 0x90])),
        // The store -> nops: fall through to `add rsp, 48h ; ret`.
        1 => Some((0, vec![0x90; 11])),
        // The store -> `jmp +7` (to the byte past the int3) and six nops.
        2 => {
            // The jump is relative to the end of its own five bytes, and it has
            // to clear the whole site: the last byte of the signature is the
            // `int3` it must land past.
            let rel = i32::try_from(site.len() - 5).ok()?;
            let mut out = vec![0xe9];
            out.extend_from_slice(&rel.to_le_bytes());
            out.extend_from_slice(&[0x90; 6]);
            Some((0, out))
        }
        _ => None,
    }
}

/// Whether the title's self-kill is defused: on unless `VICTORY_DEFUSE_ABORT=0`
/// asks for the title's own behaviour.
fn skip_abort_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DEFUSE_ABORT").is_none_or(|v| v != "0"))
}

/// Defuses the self-kill in `bytes`, site by site, and returns how many of the
/// three landed.
fn defuse_aborts(bytes: &mut [u8]) -> u8 {
    let mut done = 0;
    for (i, site) in ABORT_SITES.iter().enumerate() {
        let Some(at) = unique_site(bytes, site) else {
            continue;
        };
        let Some((offset, replacement)) = abort_replacement(i, site) else {
            continue;
        };
        let to = at + offset;
        bytes[to..to + replacement.len()].copy_from_slice(&replacement);
        done += 1;
    }
    done
}

/// The one offset at which `needle` appears in `hay`, if it appears exactly
/// once: a patch that could land in two places does not land at all.
fn unique_site(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let mut found = None;
    let mut at = 0;
    while at + needle.len() <= hay.len() {
        let Some(i) = hay[at..].windows(needle.len()).position(|w| w == needle) else {
            break;
        };
        let abs = at + i;
        if found.is_some() {
            return None;
        }
        found = Some(abs);
        at = abs + 1;
    }
    found
}

/// Every `IMAGE_REL_BASED_DIR64` base relocation: (file offset of its entry,
/// RVA it patches). Empty if the image has no readable relocation table.
fn dir64_relocations(bytes: &[u8], info: &ImageInfo) -> Vec<(usize, u32)> {
    const DIR64: u16 = 10;
    let mut out = Vec::new();
    let Some(d) = layout::data_directory_offset(bytes, dir::BASERELOC) else {
        return out;
    };
    let (Some(rva), Some(size)) = (layout::read_u32(bytes, d), layout::read_u32(bytes, d + 4))
    else {
        return out;
    };
    let Some(start) = info.rva_to_file_offset(rva).filter(|_| size != 0) else {
        return out;
    };
    let (mut at, end) = (start as usize, start as usize + size as usize);
    while at + 8 <= end {
        let (Some(page), Some(block)) =
            (layout::read_u32(bytes, at), layout::read_u32(bytes, at + 4))
        else {
            break;
        };
        let block = block as usize;
        if block < 8 || at + block > end {
            break;
        }
        for entry in (at + 8..at + block).step_by(2) {
            let Some(e) = bytes.get(entry..entry + 2) else {
                break;
            };
            let e = u16::from_le_bytes([e[0], e[1]]);
            if e >> 12 == DIR64 {
                out.push((entry, page + u32::from(e & 0xFFF)));
            }
        }
        at += block;
    }
    out
}

fn write_u16(bytes: &mut [u8], at: usize, v: u16) -> Result<(), PrepareError> {
    write(bytes, at, &v.to_le_bytes())
}
fn write_u32(bytes: &mut [u8], at: usize, v: u32) -> Result<(), PrepareError> {
    write(bytes, at, &v.to_le_bytes())
}
fn write_u64(bytes: &mut [u8], at: usize, v: u64) -> Result<(), PrepareError> {
    write(bytes, at, &v.to_le_bytes())
}
fn write(bytes: &mut [u8], at: usize, v: &[u8]) -> Result<(), PrepareError> {
    bytes
        .get_mut(at..at + v.len())
        .ok_or(PrepareError::Patch("header field outside of file"))?
        .copy_from_slice(v);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defuses_the_three_kill_sites_and_nothing_else() {
        // Each site on its own, in a buffer with room around it.
        let mut bytes = vec![0xccu8; 0x100];
        let mut at = 0x10;
        for site in ABORT_SITES {
            bytes[at..at + site.len()].copy_from_slice(site);
            at += site.len() + 8;
        }
        assert_eq!(defuse_aborts(&mut bytes), 3, "all three land");

        let mut at = 0x10;
        for (i, site) in ABORT_SITES.iter().enumerate() {
            let (offset, want) = abort_replacement(i, site).expect("every site has a replacement");
            let to = at + offset;
            assert_eq!(&bytes[to..to + want.len()], &want[..], "site {i}");
            // The bytes of the site the replacement does not cover are as they were.
            for k in 0..site.len() {
                if k < offset || k >= offset + want.len() {
                    assert_eq!(bytes[at + k], site[k], "site {i} byte {k}");
                }
            }
            at += site.len() + 8;
        }

        // The watchdog's branch falls through to `inc rdi`.
        let branch = 0x10 + ABORT_SITES[0].len() - 2;
        assert_eq!(&bytes[branch..branch + 2], &[0x90, 0x90]);

        // The reporter's store becomes nops, so it reaches `add rsp, 48h ; ret`.
        let report = 0x10 + ABORT_SITES[0].len() + 8;
        assert_eq!(&bytes[report..report + 11], &[0x90; 11]);
        assert_eq!(&bytes[report + 11..report + 16], &[0x48, 0x83, 0xc4, 0x48, 0xc3]);

        // The caller's store jumps over its own `int3`: +7 from the end of the
        // five-byte jump lands on the byte after it.
        let caller = report + ABORT_SITES[1].len() + 8;
        assert_eq!(&bytes[caller..caller + 5], &[0xe9, 0x07, 0x00, 0x00, 0x00]);
        assert_eq!(&bytes[caller + 5..caller + 11], &[0x90; 6]);
        assert_eq!(bytes[caller + 11], 0xcc, "the int3 is still there, and skipped");
        let target = caller + 5 + 7;
        assert_eq!(target, caller + 12, "the jump lands past the int3");
        assert_eq!(bytes[target], 0xcc, "the byte after the site is untouched");

        // A site that appears twice is ambiguous, and an ambiguous site lands
        // nowhere: the other two still do.
        let mut twice = vec![0xccu8; 0x100];
        twice[0x10..0x10 + ABORT_SITES[0].len()].copy_from_slice(ABORT_SITES[0]);
        twice[0x40..0x40 + ABORT_SITES[0].len()].copy_from_slice(ABORT_SITES[0]);
        twice[0x70..0x70 + ABORT_SITES[1].len()].copy_from_slice(ABORT_SITES[1]);
        assert_eq!(defuse_aborts(&mut twice), 1, "only the reporter landed");
        assert_eq!(&twice[0x10..0x10 + ABORT_SITES[0].len()], ABORT_SITES[0]);
        assert_eq!(&twice[0x40..0x40 + ABORT_SITES[0].len()], ABORT_SITES[0]);

        // A build without any of them is left alone rather than guessed at.
        let mut other = vec![0xccu8; 0x40];
        assert_eq!(defuse_aborts(&mut other), 0);
        assert!(other.iter().all(|&b| b == 0xcc));
    }

    #[test]
    fn patches_own_test_binary() {
        let original = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let prepared = prepare(&original).unwrap();
        assert!(!prepared.info.is_dll(), "info describes the original");
        assert!(prepared.info.import_count() > 0);

        let patched = ImageInfo::parse(&prepared.bytes).unwrap();
        assert!(patched.is_dll());
        assert_eq!(patched.entry_rva, 0);
        assert!(patched.imports.is_empty());
        assert_eq!(patched.dll_characteristics & dll_flags::FORCE_INTEGRITY, 0);
        if let Some(tls) = &patched.tls {
            assert_eq!(tls.callbacks_va, 0);
            let field = tls.directory_rva + layout::TLS64_ADDRESS_OF_CALLBACKS as u32;
            assert!(
                dir64_relocations(&prepared.bytes, &patched)
                    .iter()
                    .all(|&(_, target)| target != field),
                "the cleared callback pointer must not be relocated"
            );
        }
        // Nothing else moved: same sections, same size.
        assert_eq!(patched.sections.len(), prepared.info.sections.len());
        assert_eq!(prepared.bytes.len(), original.len());
    }

    #[test]
    fn keeps_iat_slots_when_import_size_excludes_the_terminator() {
        let mut original = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let info = ImageInfo::parse(&original).unwrap();
        let directory = layout::data_directory_offset(&original, dir::IMPORT).unwrap();
        // This linker layout counts the descriptors for real modules only.
        let descriptor_bytes = u32::try_from(info.imports.len()).unwrap() * IMPORT_DESCRIPTOR_SIZE;
        write_u32(&mut original, directory + 4, descriptor_bytes).unwrap();
        let prepared = prepare(&original).unwrap();
        let empty = layout::read_u32(&prepared.bytes, directory).unwrap();
        assert_eq!(
            empty,
            layout::read_u32(&original, directory).unwrap() + descriptor_bytes
        );
        assert_eq!(
            layout::read_u32(&prepared.bytes, directory + 4),
            Some(IMPORT_DESCRIPTOR_SIZE)
        );
        let at = info.rva_to_file_offset(empty).unwrap() as usize;
        assert_eq!(
            &prepared.bytes[at..at + IMPORT_DESCRIPTOR_SIZE as usize],
            &[0; 20]
        );
        let iat = layout::data_directory_offset(&original, dir::IAT).unwrap();
        assert_eq!(
            &prepared.bytes[iat..iat + layout::DATA_DIRECTORY_SIZE],
            &original[iat..iat + layout::DATA_DIRECTORY_SIZE]
        );
        assert_eq!(prepared.info.import_count(), info.import_count());
        for module in &prepared.info.imports {
            for entry in &module.entries {
                let at = info.rva_to_file_offset(entry.iat_slot_rva).unwrap() as usize;
                assert_eq!(&prepared.bytes[at..at + 8], &original[at..at + 8]);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_assigns_static_tls_to_a_prepared_dll() {
        // Model a title DLL using our own linked image. Loading a DLL leaves
        // its assigned index intact; the executable-specific redirect resets it.
        let mut original = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let flags =
            layout::file_header_offset(&original).unwrap() + layout::FILE_HEADER_CHARACTERISTICS;
        let characteristics =
            ImageInfo::parse(&original).unwrap().characteristics | file_flags::DLL;
        write_u16(&mut original, flags, characteristics).unwrap();
        let prepared = prepare(&original).unwrap();
        let info = &prepared.info;
        let tls = info.tls.as_ref().expect("the test binary uses static TLS");
        let directory = info.rva_to_file_offset(tls.directory_rva).unwrap() as usize;
        let index_va = layout::read_u64(&original, directory + 16).unwrap();
        let index_rva = index_va.checked_sub(info.image_base).unwrap();
        assert!(index_rva + 4 <= u64::from(info.size_of_image));

        let folder = tempfile::tempdir().unwrap();
        let image = crate::load(&prepared, folder.path()).unwrap();
        // SAFETY: the mapped test image contains the checked DWORD above.
        let assigned =
            unsafe { ((image.base() + index_rva as usize) as *const u32).read_unaligned() };
        // SAFETY: the prepared DLL has never been attached or given to a caller.
        unsafe { image.unload() };
        assert_ne!(
            assigned, 0,
            "the process executable already owns TLS slot zero"
        );
    }

    #[test]
    fn file_name_is_stable_per_build() {
        let original = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let a = prepare(&original).unwrap();
        let b = prepare(&original).unwrap();
        assert_eq!(a.file_name(), b.file_name());
    }
}
