//! AMD Anti-Lag 2: the driver holds the title's update thread at the start
//! of a game tick until the card can take the frame that tick makes, so the
//! frame's input is read as late as it can be. Radeon's counterpart of
//! Reflex ([`crate::reflex`]), called at the same place: just before the
//! in-game tick reads the pads.
//!
//! The calls are those of AMD's Anti-Lag 2 SDK (`ffx_antilag2_dx12.h`,
//! MIT): `AmdExtD3DCreateInterface` of `amdxc64.dll` gives an
//! `IAmdExtAntiLagApi` for the host device, whose `UpdateAntiLagState` sets
//! the mode (with a structure) and sleeps (with none). Under Proton,
//! `amdxc64.dll` is Proton's and vkd3d-proton answers the interface with
//! `VK_AMD_anti_lag` (RADV has it on every Radeon it drives); on Windows it
//! is the AMD driver's.
//!
//! Opt-in: `LARP_ANTI_LAG=1`. It is left off with an NVIDIA or Intel card,
//! where Reflex or XeLL take its place. `LARP_ANTI_LAG_FPS` sets the
//! driver's frame limit (0, the default: none).

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use windows::core::Interface;

/// `IAmdExtAntiLagApi` ("44085fbe-e839-40c5-bf38-0ebc5ab4d0a6").
const IID_ANTI_LAG: windows::core::GUID = windows::core::GUID::from_u128(0x44085fbe_e839_40c5_bf38_0ebc5ab4d0a6);

/// The SDK's `APIData_v1`.
#[repr(C)]
struct DataV1 {
    size: u32,
    version: u32,
    /// 1 on, 2 off.
    mode: u32,
    control: *const u8,
    control_len: u32,
    max_fps: u32,
}

const _: () = assert!(size_of::<DataV1>() == 32);

/// `IAmdExtAntiLagApi`'s table: `IUnknown`, then `UpdateAntiLagState`.
#[repr(C)]
struct Vtbl {
    query_interface: usize,
    add_ref: usize,
    release: usize,
    update: unsafe extern "system" fn(*mut c_void, *mut c_void) -> windows::core::HRESULT,
}

struct Api {
    /// The interface; held for the life of the process, as the device is.
    this: usize,
}

impl Api {
    /// `UpdateAntiLagState`: with `data` the mode, without the sleep.
    fn update(&self, data: *mut c_void) -> windows::core::HRESULT {
        let this = self.this as *mut c_void;
        // SAFETY: a live interface of the layout above, from the SDK's header.
        unsafe { ((**(this as *const *const Vtbl)).update)(this, data) }
    }
}

/// Whether `LARP_ANTI_LAG` asks for it.
fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("LARP_ANTI_LAG").ok().as_deref().map(str::trim),
            Some("1" | "on" | "true" | "yes" | "ON" | "TRUE" | "YES")
        )
    })
}

/// The interface with the mode on, or `None` (said once in the log).
static API: OnceLock<Option<Api>> = OnceLock::new();

fn api() -> Option<&'static Api> {
    if !wanted() {
        return None;
    }
    API.get_or_init(|| match load() {
        Ok(api) => Some(api),
        Err(why) => {
            tracing::info!("Anti-Lag 2: not available: {why}");
            None
        }
    })
    .as_ref()
}

fn load() -> Result<Api, String> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress, LoadLibraryA};
    if !larp_shader::emit::host_is_amd() {
        return Err("it needs a Radeon".into());
    }
    let host = crate::host::host().ok_or("no host device")?;
    // SAFETY: terminated names.
    let module = unsafe {
        let loaded = GetModuleHandleA(c"amdxc64.dll".as_ptr().cast());
        if loaded.is_null() { LoadLibraryA(c"amdxc64.dll".as_ptr().cast()) } else { loaded }
    };
    if module.is_null() {
        return Err("no amdxc64.dll".into());
    }
    // SAFETY: a loaded module and a terminated name.
    let create = unsafe { GetProcAddress(module, c"AmdExtD3DCreateInterface".as_ptr().cast()) }
        .ok_or("amdxc64.dll has no AmdExtD3DCreateInterface")?;
    type Create = unsafe extern "C" fn(*mut c_void, *const windows::core::GUID, *mut *mut c_void) -> windows::core::HRESULT;
    // SAFETY: the export has the SDK's signature.
    let create: Create = unsafe { std::mem::transmute(create) };
    let mut this: *mut c_void = std::ptr::null_mut();
    // SAFETY: the host device, which lives as long as the process.
    let made = unsafe { create(host.device.as_raw(), &IID_ANTI_LAG, &mut this) };
    if made.is_err() || this.is_null() {
        return Err(format!("AmdExtD3DCreateInterface refused it ({made:?}): the driver has no Anti-Lag 2"));
    }
    let api = Api { this: this as usize };
    let max_fps = std::env::var("LARP_ANTI_LAG_FPS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
    let mut data = DataV1 { size: size_of::<DataV1>() as u32, version: 1, mode: 1, control: std::ptr::null(), control_len: 0, max_fps };
    let on = api.update((&raw mut data).cast());
    if on.is_err() {
        return Err(format!("UpdateAntiLagState refused the mode ({on:?})"));
    }
    tracing::info!(max_fps, "Anti-Lag 2: on; the update thread sleeps before each game tick for as long as the driver says");
    Ok(api)
}

/// Since the last line: sleeps, their microseconds and the longest, and
/// sleeps the driver refused.
static SLEEPS: AtomicU64 = AtomicU64::new(0);
static SLEPT_US: AtomicU64 = AtomicU64::new(0);
static LONGEST_US: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);

/// The title's update thread is about to run a game tick: the driver's sleep.
pub(crate) fn tick_begin() {
    let Some(api) = api() else { return };
    let _zone = larp_tracy::zone!("Anti-Lag 2: the driver's sleep before the game tick");
    let before = Instant::now();
    if api.update(std::ptr::null_mut()).is_err() {
        REFUSED.fetch_add(1, Relaxed);
    }
    let slept = before.elapsed().as_micros() as u64;
    crate::host::note_hitch_us(crate::host::HITCH_REFLEX, slept);
    SLEEPS.fetch_add(1, Relaxed);
    SLEPT_US.fetch_add(slept, Relaxed);
    LONGEST_US.fetch_max(slept, Relaxed);
}

/// The log's line of what was counted since the last, while it is on.
pub(crate) fn line() {
    if API.get().is_none_or(Option::is_none) {
        return;
    }
    let sleeps = SLEEPS.swap(0, Relaxed);
    tracing::info!(
        "Anti-Lag 2 since the last line: {} sleeps before a game tick, {:.2} ms on average, the longest {:.1} ms; refused {}",
        sleeps,
        SLEPT_US.swap(0, Relaxed) as f64 / 1e3 / sleeps.max(1) as f64,
        LONGEST_US.swap(0, Relaxed) as f64 / 1e3,
        REFUSED.swap(0, Relaxed),
    );
}
