//! Test only (`VICTORY_READER_PROBE_LEN`, a copy's length in hex): who
//! touches the title memory of a copy of that length on the CPU's side.
//!
//! Once a second the memory is made inaccessible; the first access to each
//! 4 KiB page then faults, is counted by the code address it came from (the
//! title's image, ours, or another module), read or write, and the page is
//! made read-write again before the access is made again. Nothing changes
//! for what is drawn; every access in the second after an arming is seen
//! once per page.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::OnceLock;

const PAGE: usize = 4096;
/// Distinct code addresses kept, by hash.
const SLOTS: usize = 256;

/// The memory watched: start, bytes (0 until a copy of that length is seen).
static AT: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
/// Per slot: the code address (0: free), reads, writes, the lowest and the
/// highest offset touched.
static CODE: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
static READS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static WRITES: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static LOW: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(usize::MAX) }; SLOTS];
static HIGH: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
static ARMINGS: AtomicU64 = AtomicU64::new(0);
/// Callers kept per slot.
const DEPTH: usize = 12;
static CHAIN: [[AtomicUsize; DEPTH]; SLOTS] = [const { [const { AtomicUsize::new(0) }; DEPTH] }; SLOTS];
static LOST: AtomicU64 = AtomicU64::new(0);

fn wanted() -> Option<u64> {
    static LEN: OnceLock<Option<u64>> = OnceLock::new();
    *LEN.get_or_init(|| {
        std::env::var("VICTORY_READER_PROBE_LEN")
            .ok()
            .and_then(|v| u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok())
    })
}

/// A copy of title memory at `start`, `len` bytes long: the first one of the
/// wanted length starts the probe.
pub(crate) fn saw(start: u64, len: u64) {
    let Some(want) = wanted() else { return };
    if len != want || AT[1].load(Relaxed) != 0 {
        return;
    }
    if AT[0].compare_exchange(0, start as usize, Relaxed, Relaxed).is_err() {
        return;
    }
    AT[1].store(len as usize, Relaxed);
    install();
    tracing::info!(at = format_args!("{start:#x}"), len = format_args!("{len:#x}"), "reader probe: watching");
    std::thread::spawn(|| {
        let (start, len) = (AT[0].load(Relaxed), AT[1].load(Relaxed));
        // Whole pages inside the copy only: a page shared with other memory
        // is left alone.
        let first = start.next_multiple_of(PAGE);
        let end = (start + len) & !(PAGE - 1);
        let mut told = std::time::Instant::now();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(1000));
            let mut old = 0;
            // SAFETY: the title's own committed memory; every fault on it
            // is taken by `on_fault`, which makes the page read-write again.
            unsafe {
                windows_sys::Win32::System::Memory::VirtualProtect(
                    first as *const _,
                    end - first,
                    windows_sys::Win32::System::Memory::PAGE_NOACCESS,
                    &mut old,
                );
            }
            ARMINGS.fetch_add(1, Relaxed);
            if told.elapsed().as_secs() >= 10 {
                told = std::time::Instant::now();
                report(start);
            }
        }
    });
}

fn install() {
    use windows_sys::Win32::System::Diagnostics::Debug::AddVectoredExceptionHandler;
    // SAFETY: the handler touches only the probe's counters and the
    // protection of the probed pages.
    unsafe { AddVectoredExceptionHandler(1, Some(on_fault)) };
}

unsafe extern "system" fn on_fault(info: *mut windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS) -> i32 {
    use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
    use windows_sys::Win32::System::Diagnostics::Debug::{EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH};
    // SAFETY: the system passes the exception being dispatched.
    let r = unsafe { &*(*info).ExceptionRecord };
    if r.ExceptionCode != EXCEPTION_ACCESS_VIOLATION || r.NumberParameters < 2 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let (start, len) = (AT[0].load(Relaxed), AT[1].load(Relaxed));
    let address = r.ExceptionInformation[1];
    if len == 0 || address < start || address >= start + len {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let page = address & !(PAGE - 1);
    let mut old = 0;
    // SAFETY: a page of the probed memory, read-write as it was.
    unsafe {
        windows_sys::Win32::System::Memory::VirtualProtect(
            page as *const _,
            PAGE,
            windows_sys::Win32::System::Memory::PAGE_READWRITE,
            &mut old,
        )
    };
    // Our copy routines are leaves in assembly (`crate::safecopy`): the
    // address that called them is at the top of the stack, and says more.
    // SAFETY: the context the system passes; the stack of the faulting
    // thread is readable.
    let caller = unsafe { *(((*(*info).ContextRecord).Rsp) as *const usize) };
    let code = if is_safecopy(r.ExceptionAddress as usize) { caller } else { r.ExceptionAddress as usize };
    // The chain of callers: the handler's stack walks through the system's
    // dispatcher into the faulting thread's frames; those from `code` on are
    // kept, and the slot is keyed by them all.
    let mut frames = [std::ptr::null_mut::<core::ffi::c_void>(); 40];
    // SAFETY: a buffer of that many frames.
    let n = unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace(0, 40, frames.as_mut_ptr(), std::ptr::null_mut())
    } as usize;
    let from = frames[..n].iter().position(|&f| f as usize == code).unwrap_or(n);
    let mut chain = [0usize; DEPTH];
    for (i, f) in frames[from.min(n)..n].iter().take(DEPTH).enumerate() {
        chain[i] = *f as usize;
    }
    chain[0] = code;
    let key = chain.iter().fold(0usize, |h, &f| (h ^ f).wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1;
    let write = r.ExceptionInformation[0] == 1;
    let offset = address - start;
    let code = key;
    let mut slot = (code.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) % SLOTS;
    for _ in 0..SLOTS {
        match CODE[slot].compare_exchange(0, code, Relaxed, Relaxed) {
            Ok(_) => break,
            Err(held) if held == code => break,
            Err(_) => slot = (slot + 1) % SLOTS,
        }
    }
    if CODE[slot].load(Relaxed) != code {
        LOST.fetch_add(1, Relaxed);
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    if CHAIN[slot][0].load(Relaxed) == 0 {
        for (i, &f) in chain.iter().enumerate() {
            CHAIN[slot][i].store(f, Relaxed);
        }
    }
    if write { &WRITES[slot] } else { &READS[slot] }.fetch_add(1, Relaxed);
    LOW[slot].fetch_min(offset, Relaxed);
    HIGH[slot].fetch_max(offset, Relaxed);
    EXCEPTION_CONTINUE_EXECUTION
}

/// Whether `code` lies in our copy routines in assembly: within 4 KiB past
/// `victory_safe_copy`, which they follow.
fn is_safecopy(code: usize) -> bool {
    unsafe extern "system" {
        fn victory_safe_copy(dst: *mut u8, src: *const u8, len: usize) -> u32;
    }
    let at = victory_safe_copy as *const () as usize;
    code >= at && code < at + 4096
}

/// The module holding `code` and the offset in it.
fn module_of(code: usize) -> String {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
        GetModuleHandleExW,
    };
    let mut module = std::ptr::null_mut();
    // SAFETY: looks the address up; no reference is taken.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            code as *const u16,
            &mut module,
        )
    } != 0;
    if !found {
        return format!("{code:#x} (no module: the title's image or code made at run time)");
    }
    let mut name = [0u16; 260];
    // SAFETY: a buffer of that many characters.
    let n = unsafe { GetModuleFileNameW(module, name.as_mut_ptr(), name.len() as u32) } as usize;
    let path = String::from_utf16_lossy(&name[..n]);
    let file = path.rsplit('\\').next().unwrap_or(&path).to_owned();
    format!("{file}+{:#x}", code - module as usize)
}

fn report(start: usize) {
    let mut rows: Vec<(u64, u64, usize, usize, usize)> = (0..SLOTS)
        .filter_map(|i| {
            let code = CODE[i].load(Relaxed);
            (code != 0).then(|| (READS[i].load(Relaxed), WRITES[i].load(Relaxed), i, LOW[i].load(Relaxed), HIGH[i].load(Relaxed)))
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.0 + r.1));
    let lines: Vec<String> = rows
        .iter()
        .take(12)
        .map(|&(reads, writes, i, low, high)| {
            let chain: Vec<String> =
                CHAIN[i].iter().map(|f| f.load(Relaxed)).take_while(|&f| f != 0).map(module_of).collect();
            format!("reads {reads} writes {writes} offsets {low:#x}-{high:#x} chain {}", chain.join(";"))
        })
        .collect();
    tracing::info!(
        "reader probe at {start:#x}: {} armings, {} code addresses, {} faults lost; by code: {}",
        ARMINGS.load(Relaxed),
        rows.len(),
        LOST.load(Relaxed),
        lines.join(" | ")
    );
}
