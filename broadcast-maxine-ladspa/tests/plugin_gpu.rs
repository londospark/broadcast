//! End-to-end test of the built LADSPA plugin on a real NVIDIA GPU, driven
//! the way PipeWire drives it. Ignored by default (CI has no GPU). Build the
//! plugin against the full SDK first (`NVAFX_SDK=<full SDK> cargo build
//! --release -p broadcast-maxine-ladspa`), then run with the SDK's libraries
//! on the loader path:
//!
//! ```sh
//! SDK=~/.local/share/nvidia-maxine-sdk/current
//! NVAFX_SDK=$SDK \
//! LD_LIBRARY_PATH=$SDK/nvafx/lib:$SDK/features/denoiser/lib:$SDK/features/dereverb_denoiser/lib:$SDK/external/cuda/lib \
//! BROADCAST_MAXINE_PLUGIN=target/release/libbroadcast_maxine_ladspa.so \
//!   cargo test -p broadcast-maxine-ladspa --release -- --ignored
//! ```

use std::ffi::{c_char, c_int, c_ulong, c_void, CStr, CString};

type Handle = *mut c_void;

/// `LADSPA_Descriptor` from ladspa.h.
#[repr(C)]
struct Descriptor {
    unique_id: c_ulong,
    label: *const c_char,
    properties: c_int,
    name: *const c_char,
    maker: *const c_char,
    copyright: *const c_char,
    port_count: c_ulong,
    port_descriptors: *const c_int,
    port_names: *const *const c_char,
    port_range_hints: *const c_void,
    implementation_data: *mut c_void,
    instantiate: unsafe extern "C" fn(*const Descriptor, c_ulong) -> Handle,
    connect_port: unsafe extern "C" fn(Handle, c_ulong, *mut f32),
    activate: Option<unsafe extern "C" fn(Handle)>,
    run: unsafe extern "C" fn(Handle, c_ulong),
    run_adding: Option<unsafe extern "C" fn(Handle, c_ulong)>,
    set_run_adding_gain: Option<unsafe extern "C" fn(Handle, f32)>,
    deactivate: Option<unsafe extern "C" fn(Handle)>,
    cleanup: unsafe extern "C" fn(Handle),
}

extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
}
const RTLD_NOW: c_int = 2;

const RATE: usize = 48_000;
const QUANTUM: usize = 1024;

fn descriptors() -> (&'static Descriptor, &'static Descriptor) {
    let path = std::env::var("BROADCAST_MAXINE_PLUGIN")
        .unwrap_or_else(|_| "target/release/libbroadcast_maxine_ladspa.so".into());
    let c_path = CString::new(path.clone()).unwrap();
    unsafe {
        let lib = dlopen(c_path.as_ptr(), RTLD_NOW);
        assert!(
            !lib.is_null(),
            "dlopen {path}: {}",
            CStr::from_ptr(dlerror()).to_string_lossy()
        );
        let sym = dlsym(lib, c"ladspa_descriptor".as_ptr());
        assert!(!sym.is_null(), "no ladspa_descriptor in {path}");
        let get: unsafe extern "C" fn(c_ulong) -> *const Descriptor = std::mem::transmute(sym);
        (&*get(0), &*get(1))
    }
}

/// Run `left`/`right` through one plugin instance in PipeWire-sized quanta,
/// returning both outputs.
fn process(desc: &Descriptor, left: &[f32], right: &[f32]) -> (Vec<f32>, Vec<f32>) {
    let n = left.len();
    let (mut out_l, mut out_r) = (vec![0.0f32; n], vec![0.0f32; n]);
    let mut buf = [vec![0.0f32; QUANTUM], vec![0.0f32; QUANTUM]];
    let mut obuf = [vec![0.0f32; QUANTUM], vec![0.0f32; QUANTUM]];
    let mut intensity = 1.0f32;
    unsafe {
        let h = (desc.instantiate)(desc, RATE as c_ulong);
        assert!(!h.is_null(), "instantiate failed — is NVAFX_SDK set?");
        (desc.connect_port)(h, 0, buf[0].as_mut_ptr());
        (desc.connect_port)(h, 1, buf[1].as_mut_ptr());
        (desc.connect_port)(h, 2, obuf[0].as_mut_ptr());
        (desc.connect_port)(h, 3, obuf[1].as_mut_ptr());
        (desc.connect_port)(h, 4, &mut intensity);
        (desc.activate.unwrap())(h);
        for start in (0..n).step_by(QUANTUM) {
            let len = QUANTUM.min(n - start);
            buf[0][..len].copy_from_slice(&left[start..start + len]);
            buf[1][..len].copy_from_slice(&right[start..start + len]);
            (desc.run)(h, len as c_ulong);
            out_l[start..start + len].copy_from_slice(&obuf[0][..len]);
            out_r[start..start + len].copy_from_slice(&obuf[1][..len]);
        }
        (desc.cleanup)(h);
    }
    (out_l, out_r)
}

/// Deterministic noisy "voice": a few harmonics of a gliding pitch plus
/// broadband noise, different per `seed`.
fn signal(seed: u32, seconds: usize) -> Vec<f32> {
    let mut x = seed.wrapping_mul(2_654_435_761).max(1);
    (0..RATE * seconds)
        .map(|i| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let t = i as f32 / RATE as f32;
            let f0 = 120.0 + 40.0 * (t * 0.7 + seed as f32).sin();
            let voice: f32 = (1..5)
                .map(|k| (std::f32::consts::TAU * f0 * k as f32 * t).sin() / k as f32)
                .sum();
            0.2 * voice + 0.1 * (x as f32 / u32::MAX as f32 - 0.5)
        })
        .collect()
}

fn max_diff(a: &[f32], b: &[f32]) -> f32 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0, f32::max)
}

fn rms(a: &[f32]) -> f32 {
    (a.iter().map(|x| x * x).sum::<f32>() / a.len() as f32).sqrt()
}

#[test]
#[ignore = "needs an NVIDIA GPU and the Maxine runtime; see the module docs"]
fn stereo_channels_match_mono_and_stay_independent() {
    let (mono, stereo) = descriptors();
    let (left, right) = (signal(1, 3), signal(2, 3));

    // Stereo runs L and R as two streams of one handle.
    let (st_l, st_r) = process(stereo, &left, &right);
    // Mono reference for each channel. The second run reuses the cached
    // handle, so it also checks that NvAFX_Reset gives a clean start.
    let (mono_l, _) = process(mono, &left, &left);
    let (mono_r, _) = process(mono, &right, &right);

    assert!(
        rms(&st_l) > 1e-4 && rms(&st_r) > 1e-4,
        "plugin output is silent"
    );
    assert!(
        max_diff(&st_l, &left) > 1e-3,
        "left passed through unprocessed"
    );
    assert!(
        max_diff(&st_l, &mono_l) < 1e-5,
        "stereo L differs from mono: {}",
        max_diff(&st_l, &mono_l)
    );
    assert!(
        max_diff(&st_r, &mono_r) < 1e-5,
        "stereo R differs from mono: {}",
        max_diff(&st_r, &mono_r)
    );
    assert!(
        max_diff(&st_l, &st_r) > 1e-3,
        "channels bled into each other"
    );
}

#[test]
#[ignore = "needs an NVIDIA GPU and the Maxine runtime; see the module docs"]
fn oversized_quantum_passes_through_instead_of_overrunning() {
    let (mono, _) = descriptors();
    let input = signal(3, 1);
    let n = 16_384; // bigger than the plugin's ring buffers
    let mut buf = input[..n].to_vec();
    let mut out = vec![0.0f32; n];
    let mut unused = vec![0.0f32; n];
    let mut intensity = 1.0f32;
    unsafe {
        let h = (mono.instantiate)(mono, RATE as c_ulong);
        (mono.connect_port)(h, 0, buf.as_mut_ptr());
        (mono.connect_port)(h, 1, unused.as_mut_ptr());
        (mono.connect_port)(h, 2, out.as_mut_ptr());
        (mono.connect_port)(h, 3, unused.as_mut_ptr());
        (mono.connect_port)(h, 4, &mut intensity);
        (mono.activate.unwrap())(h);
        (mono.run)(h, n as c_ulong);
        (mono.cleanup)(h);
    }
    assert_eq!(out, input[..n]);
}
