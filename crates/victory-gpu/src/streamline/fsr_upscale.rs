//! AMD FSR upscaling on the PC (the FidelityFX API's upscaler, FSR 4.1.2
//! where AMD's SDK offers it for the card, else the newest FSR 3.1), in the
//! place DLSS takes on NVIDIA cards: the title's upscale dispatch is recorded
//! by AMD's PC upscaler at that place of the title's command list, from the
//! same textures into the same output, and the title's own console FidelityFX
//! does not run on it. Its depth and motion vectors are noted for FSR 3 frame
//! generation as they are with DLSS.
//!
//! - `VICTORY_FSR_UPSCALE=auto`: where DLSS upscaling is not available (an AMD
//!   or Intel card, or no NVIDIA files); `1`: always, in place of DLSS; unset
//!   or `0`: never. The scene's size is `VICTORY_DLSS_MODE`'s, as with DLSS.
//! - `VICTORY_FIDELITYFX_DIR`: the folder of AMD's signed
//!   `amd_fidelityfx_upscaler_dx12.dll` (FidelityFX SDK 2.x `signedbin`),
//!   the folder FSR 3 frame generation loads its DLLs from.
//! - `VICTORY_FSR_SHARPNESS=<0..1>`: FSR's own sharpening (off unless set).
//!
//! Anything missing (the DLL, its signature, a provider for the card) leaves
//! the upscaling to DLSS or the title as before, with a warning in the log.

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::fsr::{Floats, Header, Resource};
use super::{Library, plan};

const UPSCALER: &str = "amd_fidelityfx_upscaler_dx12.dll";

const OK: u32 = 0;

// Structure types (ffx_api.h, ffx_upscale.h, ffx_api_dx12.h of FidelityFX SDK 2.x).
const CREATE_BACKEND_DX12: u64 = 0x0000_0002;
const QUERY_GET_VERSIONS: u64 = 4;
const OVERRIDE_VERSION: u64 = 5;
const QUERY_GET_PROVIDER_VERSION: u64 = 6;
const CREATE_UPSCALE: u64 = 0x0001_0000;
const DISPATCH_UPSCALE: u64 = 0x0001_0001;

#[repr(C)]
struct CreateUpscale {
    header: Header,
    flags: u32,
    max_render: [u32; 2],
    max_output: [u32; 2],
    message: *const c_void,
}

#[repr(C)]
struct CreateBackend {
    header: Header,
    device: *mut c_void,
}

#[repr(C)]
struct OverrideVersion {
    header: Header,
    id: u64,
}

#[repr(C)]
struct GetVersions {
    header: Header,
    create_kind: u64,
    device: *mut c_void,
    count: *mut u64,
    ids: *mut u64,
    names: *mut *const c_char,
}

#[repr(C)]
struct ProviderVersion {
    header: Header,
    id: u64,
    name: *const c_char,
}

#[repr(C)]
struct DispatchUpscale {
    header: Header,
    list: *mut c_void,
    /// Colour, depth, motion vectors, exposure, reactive, transparency and
    /// composition, output.
    resources: [Resource; 7],
    jitter: Floats,
    motion_scale: Floats,
    render: [u32; 2],
    output: [u32; 2],
    sharpening: bool,
    sharpness: f32,
    frame_ms: f32,
    pre_exposure: f32,
    reset: bool,
    near: f32,
    far: f32,
    fov_y: f32,
    meters: f32,
    flags: u32,
}

const _: () = assert!(size_of::<CreateUpscale>() == 0x30);
const _: () = assert!(size_of::<DispatchUpscale>() == 0x1b0);
const _: () = assert!(std::mem::offset_of!(DispatchUpscale, jitter) == 0x168);
const _: () = assert!(std::mem::offset_of!(DispatchUpscale, near) == 0x19c);

type Context = *mut c_void;
type Create = unsafe extern "C" fn(*mut Context, *mut Header, *const c_void) -> u32;
type Destroy = unsafe extern "C" fn(*mut Context, *const c_void) -> u32;
type Call = unsafe extern "C" fn(*mut Context, *mut Header) -> u32;

struct Ffx {
    _library: Library,
    create: Create,
    destroy: Destroy,
    query: Call,
    dispatch: Call,
    /// The provider asked for, and its name (`4.1.2`, `3.1.5`).
    provider: (u64, String),
}

// SAFETY: the DLL's functions; its contexts are used under [`STATE`]'s lock.
unsafe impl Send for Ffx {}
// SAFETY: as above.
unsafe impl Sync for Ffx {}

static FFX: OnceLock<Ffx> = OnceLock::new();

/// One PC upscaler context: what it was made for.
struct Made {
    context: Box<Context>,
    output: [u32; 2],
    max_render: [u32; 2],
    flags: u32,
}

#[derive(Default)]
struct State {
    /// By the title's FidelityFX context.
    contexts: HashMap<usize, Made>,
    /// Contexts made again for other sizes: let go when the title lets its
    /// own go (everything submitted has run by then).
    retired: Vec<Context>,
}

// SAFETY: FidelityFX contexts, used under the lock.
unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(s.get_or_insert_with(State::default))
}

/// `VICTORY_FSR_UPSCALE`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Asked {
    #[default]
    Off,
    /// Where DLSS upscaling is not available.
    Auto,
    /// Always, in place of DLSS.
    On,
}

impl Asked {
    pub fn from_env() -> Asked {
        match std::env::var("VICTORY_FSR_UPSCALE").as_deref().map(str::trim) {
            Ok("1") | Ok("on") => Asked::On,
            Ok("auto") => Asked::Auto,
            _ => Asked::Off,
        }
    }
}

/// Loads AMD's upscaler from `dir` (signature checked) and picks the provider
/// for the host device; whether it is in.
pub(crate) fn init(dir: &Path, device: &ID3D12Device) -> bool {
    if FFX.get().is_some() {
        return true;
    }
    match load(dir, device) {
        Ok(ffx) => {
            let provider = ffx.provider.1.clone();
            let _ = FFX.set(ffx);
            if provider.starts_with("4.") {
                tracing::info!(folder = %dir.display(), provider, "FSR upscaling: AMD's PC upscaler loaded (signature valid)");
            } else {
                tracing::warn!(folder = %dir.display(), provider, "FSR upscaling: AMD's SDK offers this card no FSR 4; FSR 3.1 upscales in its place");
            }
            true
        }
        Err(why) => {
            tracing::warn!(folder = %dir.display(), "FSR upscaling: {why}; it stays off");
            false
        }
    }
}

/// Whether the PC upscaler is loaded.
pub(crate) fn loaded() -> bool {
    FFX.get().is_some()
}

fn load(dir: &Path, device: &ID3D12Device) -> Result<Ffx, String> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    let path = std::path::absolute(dir.join(UPSCALER)).map_err(|e| e.to_string())?;
    if !path.is_file() {
        return Err(format!("{} is missing", path.display()));
    }
    super::verify_signature(&path)?;
    let file = super::wide(&path);
    // Its own folder and System32 only, never the current folder.
    // SAFETY: a NUL-terminated full path.
    let module =
        unsafe { LoadLibraryExW(file.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        return Err(format!("{UPSCALER} did not load ({})", std::io::Error::last_os_error()));
    }
    let library = Library(module);
    let find = |name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{UPSCALER} has no {}", name.to_string_lossy()))
    };
    // SAFETY: the API's exports, with its signatures.
    let (create, destroy, query, dispatch) = unsafe {
        (
            std::mem::transmute::<*const c_void, Create>(find(c"ffxCreateContext")?),
            std::mem::transmute::<*const c_void, Destroy>(find(c"ffxDestroyContext")?),
            std::mem::transmute::<*const c_void, Call>(find(c"ffxQuery")?),
            std::mem::transmute::<*const c_void, Call>(find(c"ffxDispatch")?),
        )
    };
    let provider = choose(offered(query, device)?)?;
    Ok(Ffx { _library: library, create, destroy, query, dispatch, provider })
}

/// The upscaler versions the SDK offers for `device`: (id, name).
fn offered(query: Call, device: &ID3D12Device) -> Result<Vec<(u64, String)>, String> {
    let mut count = 0u64;
    let mut ask = GetVersions {
        header: Header::new(QUERY_GET_VERSIONS),
        create_kind: CREATE_UPSCALE,
        device: device.as_raw(),
        count: &mut count,
        ids: std::ptr::null_mut(),
        names: std::ptr::null_mut(),
    };
    // SAFETY: a version query naming the host device.
    let code = unsafe { query(std::ptr::null_mut(), &mut ask.header) };
    if code != OK || count == 0 {
        return Err(format!("it offers no upscaler for this card (code {code})"));
    }
    let mut ids = vec![0u64; count as usize];
    let mut names = vec![std::ptr::null::<c_char>(); count as usize];
    ask.ids = ids.as_mut_ptr();
    ask.names = names.as_mut_ptr();
    // SAFETY: as above, with room for `count` of each.
    let code = unsafe { query(std::ptr::null_mut(), &mut ask.header) };
    if code != OK {
        return Err(format!("its upscaler versions could not be asked (code {code})"));
    }
    Ok(ids
        .into_iter()
        .zip(names)
        .take(count as usize)
        .filter(|(_, n)| !n.is_null())
        // SAFETY: NUL-terminated names the DLL keeps.
        .map(|(id, n)| (id, unsafe { CStr::from_ptr(n) }.to_string_lossy().into_owned()))
        .collect())
}

/// The patch number of an FSR 3.1 name (`3.1.5` → 5).
fn fsr_3_1_patch(name: &str) -> Option<u32> {
    let patch = name.strip_prefix("3.1.")?;
    let digits = patch.len() - patch.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    patch[..digits].parse().ok()
}

/// FSR 4 where it is offered (the newest), else the newest FSR 3.1.
fn choose(offered: Vec<(u64, String)>) -> Result<(u64, String), String> {
    let major = |n: &str| n.split('.').next().and_then(|m| m.parse::<u32>().ok()).unwrap_or(0);
    if let Some(best) = offered.iter().filter(|(_, n)| major(n) == 4).max_by(|a, b| version_key(&a.1).cmp(&version_key(&b.1))) {
        return Ok(best.clone());
    }
    if let Some(best) = offered.iter().filter_map(|o| fsr_3_1_patch(&o.1).map(|p| (p, o))).max_by_key(|(p, _)| *p) {
        return Ok(best.1.clone());
    }
    let names: Vec<&str> = offered.iter().map(|(_, n)| n.as_str()).collect();
    Err(format!("it offers neither FSR 4 nor FSR 3.1 for this card (offered: {})", names.join(", ")))
}

fn version_key(name: &str) -> Vec<u32> {
    name.split(|c: char| !c.is_ascii_digit()).filter(|p| !p.is_empty()).filter_map(|p| p.parse().ok()).collect()
}

/// `VICTORY_FSR_SHARPNESS`, if set and above 0.
fn sharpness() -> Option<f32> {
    static S: OnceLock<Option<f32>> = OnceLock::new();
    *S.get_or_init(|| {
        std::env::var("VICTORY_FSR_SHARPNESS").ok().and_then(|v| v.trim().parse::<f32>().ok()).filter(|s| *s > 0.0).map(|s| s.min(1.0))
    })
}

/// The PC upscaler's context for the title's `title_context`, made (again)
/// for `camera`'s output and flags.
fn context_for<'a>(ffx: &Ffx, s: &'a mut State, device: &ID3D12Device, title_context: usize, camera: &plan::Camera) -> Result<&'a mut Made, String> {
    let fits = s.contexts.get(&title_context).is_some_and(|m| {
        m.output == camera.output && m.flags == camera.flags && m.max_render[0] >= camera.render[0] && m.max_render[1] >= camera.render[1]
    });
    if !fits {
        if let Some(old) = s.contexts.remove(&title_context) {
            s.retired.push(*old.context);
        }
        // The output's size bounds the render size the title may ask for.
        let max_render = [camera.output[0].max(camera.render[0]), camera.output[1].max(camera.render[1])];
        let mut version = OverrideVersion { header: Header::new(OVERRIDE_VERSION), id: ffx.provider.0 };
        let mut backend = CreateBackend { header: Header::new(CREATE_BACKEND_DX12), device: device.as_raw() };
        backend.header.next = &raw mut version.header;
        let mut create = CreateUpscale {
            header: Header::new(CREATE_UPSCALE),
            flags: camera.flags,
            max_render,
            max_output: camera.output,
            message: std::ptr::null(),
        };
        create.header.next = &raw mut backend.header;
        let mut context: Box<Context> = Box::new(std::ptr::null_mut());
        // SAFETY: a creation chain that lives through the call (the API keeps
        // nothing of it past creation for the upscaler).
        let code = unsafe { (ffx.create)(&mut *context, &mut create.header, std::ptr::null()) };
        if code != OK || context.is_null() {
            return Err(format!("its context was not made (code {code}, output {:?}, flags {:#x})", camera.output, camera.flags));
        }
        let mut version = ProviderVersion { header: Header::new(QUERY_GET_PROVIDER_VERSION), id: 0, name: std::ptr::null() };
        // SAFETY: a provider query on the context just made.
        let code = unsafe { (ffx.query)(&mut *context, &mut version.header) };
        let name = if code == OK && !version.name.is_null() {
            // SAFETY: a NUL-terminated name the DLL keeps.
            unsafe { CStr::from_ptr(version.name) }.to_string_lossy().into_owned()
        } else {
            "?".into()
        };
        tracing::info!(
            provider = name,
            output = ?camera.output,
            max_render = ?max_render,
            flags = format_args!("{:#x}", camera.flags),
            "FSR upscaling: context made for the title's upscaler"
        );
        s.contexts.insert(title_context, Made { context, output: camera.output, max_render, flags: camera.flags });
    }
    Ok(s.contexts.get_mut(&title_context).expect("made above"))
}

/// Records the upscaling of `textures` (host textures in the D3D12 states
/// given; as [`super::evaluate`] prepares them for DLSS) into the open host
/// list `list`, for the title's upscaler context `title_context`.
pub(crate) fn record(
    list: &ID3D12GraphicsCommandList,
    textures: &[Option<(ID3D12Resource, u32)>; 7],
    title_context: usize,
    camera: &plan::Camera,
    pre_exposure: f32,
    frame_ms: f32,
) -> Result<(), String> {
    let ffx = FFX.get().ok_or("AMD's upscaler is not loaded")?;
    let device = crate::host::host().map(|h| h.device.clone()).ok_or("there is no host device")?;
    let resources = std::array::from_fn(|i| match &textures[i] {
        Some((texture, state)) => Resource::texture(texture, *state),
        None => Resource::NONE,
    });
    let sharpness = sharpness();
    let mut dispatch = DispatchUpscale {
        header: Header::new(DISPATCH_UPSCALE),
        list: list.as_raw(),
        resources,
        jitter: Floats { x: camera.jitter[0], y: camera.jitter[1] },
        motion_scale: Floats { x: camera.motion_scale[0], y: camera.motion_scale[1] },
        render: camera.render,
        output: camera.output,
        sharpening: sharpness.is_some(),
        sharpness: sharpness.unwrap_or(0.0),
        frame_ms,
        pre_exposure: if pre_exposure > 0.0 { pre_exposure } else { 1.0 },
        reset: camera.reset,
        near: camera.near,
        far: camera.far,
        fov_y: camera.fov_y,
        meters: 1.0,
        flags: 0,
    };
    state(|s| {
        let made = context_for(ffx, s, &device, title_context, camera)?;
        // SAFETY: our context and a filled description of live host textures
        // in the states they are in where `list` records this.
        let code = unsafe { (ffx.dispatch)(&mut *made.context, &mut dispatch.header) };
        if code != OK {
            return Err(format!("AMD's upscaler refused the dispatch (code {code})"));
        }
        Ok(())
    })
}

/// The title let its upscaler context go (everything it submitted has run):
/// ours for it go too, with the ones made again before.
pub(crate) fn destroyed(title_context: usize) {
    let Some(ffx) = FFX.get() else { return };
    state(|s| {
        let mut gone: Vec<Context> = std::mem::take(&mut s.retired);
        gone.extend(s.contexts.remove(&title_context).map(|m| *m.context));
        for mut context in gone {
            // SAFETY: our context; nothing in flight names it.
            unsafe { (ffx.destroy)(&mut context, std::ptr::null()) };
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offered(names: &[&str]) -> Vec<(u64, String)> {
        names.iter().zip(1..).map(|(n, id)| (id, n.to_string())).collect()
    }

    /// FSR 4 where offered (the newest), else the newest FSR 3.1.
    #[test]
    fn the_provider_is_fsr_4_else_the_newest_3_1() {
        assert_eq!(choose(offered(&["3.1.5", "4.1.2", "2.3.4"])), Ok((2, "4.1.2".into())));
        assert_eq!(choose(offered(&["4.0.3", "4.1.2 (ML)", "3.1.5"])), Ok((2, "4.1.2 (ML)".into())));
        assert_eq!(choose(offered(&["2.3.4", "3.1.4", "3.1.5"])), Ok((3, "3.1.5".into())));
        assert_eq!(choose(offered(&["3.1.10", "3.1.9"])), Ok((1, "3.1.10".into())));
        assert!(choose(offered(&["2.3.4"])).unwrap_err().contains("2.3.4"));
    }

    #[test]
    fn the_switch_reads_as_asked() {
        // (From the environment in the program; the names here.)
        assert_eq!(Asked::default(), Asked::Off);
    }
}
