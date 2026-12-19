//! Decoder thread: H.264 access units in, the newest I420 picture out.
//!
//! Only the latest picture is kept. If the renderer has not taken the previous one yet it is
//! overwritten: for a live viewer showing a late frame is worse than skipping it.

use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::sync::Mutex;
use std::time::Instant;

use std::ptr::null_mut;

use openh264::decoder::Decoder;
use openh264_sys2::{
    DECODER_OPTION_ERROR_CON_IDC, ERROR_CON_SLICE_MV_COPY_CROSS_IDR, SBufferInfo, dsErrorFree,
    dsNoParamSets,
};

use crate::whep::{AccessUnit, Shared};

/// A tightly packed I420 picture (no row padding).
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

#[derive(Default)]
pub struct Stats {
    pub decoded: u64,
    pub overwritten: u64,
    pub errors: u64,
    pub concealed: u64,
    pub decode_micros: u64,
}

pub struct Slot {
    pub picture: Mutex<Option<Picture>>,
    /// Hardware path: the picture lives in a GPU texture; this flags that it is new.
    pub fresh: std::sync::atomic::AtomicBool,
    pub stats: Mutex<Stats>,
}

pub fn run(
    units: Receiver<AccessUnit>,
    slot: &Slot,
    shared: &Shared,
    on_picture: impl Fn(),
) -> Result<(), openh264::Error> {
    let mut decoder = Decoder::new()?;
    // Conceal lost slices from neighbouring data instead of freezing until the next IDR, as
    // browsers do. The safe wrapper offers no setter for this, so go through the raw API.
    unsafe {
        let mut idc = ERROR_CON_SLICE_MV_COPY_CROSS_IDR as i32;
        decoder
            .raw_api()
            .set_option(DECODER_OPTION_ERROR_CON_IDC, (&raw mut idc).cast());
    }
    // Wait for an IDR before feeding the decoder, so it never starts mid-GOP.
    let mut synced = false;

    for unit in units {
        if !synced {
            if !contains_idr(&unit) {
                shared.keyframe_wanted.store(true, Ordering::Relaxed);
                continue;
            }
            synced = true;
        }

        let t0 = Instant::now();
        let (state, picture) = decode_concealed(&mut decoder, &unit);
        let took = t0.elapsed().as_micros() as u64;

        if state != dsErrorFree {
            // Damaged references: keep showing concealed pictures, but ask for a clean IDR.
            shared.keyframe_wanted.store(true, Ordering::Relaxed);
            if state & dsNoParamSets != 0 {
                synced = false;
            }
        }

        let mut stats = slot.stats.lock().unwrap();
        if state != dsErrorFree {
            if picture.is_some() {
                stats.concealed += 1;
            } else {
                stats.errors += 1;
            }
        }
        if let Some(picture) = picture.filter(|_| !shared.paused.load(Ordering::Relaxed)) {
            shared.set_state(crate::whep::StreamState::Live);
            stats.decoded += 1;
            stats.decode_micros += took;
            drop(stats);
            if slot.picture.lock().unwrap().replace(picture).is_some() {
                slot.stats.lock().unwrap().overwritten += 1;
            }
            on_picture();
        }
    }
    Ok(())
}

/// Decodes one access unit, returning the decoder state and any picture it produced, even a
/// concealed one (the safe `Decoder::decode` discards pictures whenever the state is non-zero).
fn decode_concealed(decoder: &mut Decoder, unit: &[u8]) -> (i32, Option<Picture>) {
    let mut dst = [null_mut::<u8>(); 3];
    let mut info = SBufferInfo::default();
    unsafe {
        let state = decoder.raw_api().decode_frame_no_delay(
            unit.as_ptr(),
            unit.len() as i32,
            dst.as_mut_ptr(),
            &raw mut info,
        );
        if info.iBufferStatus != 1 || dst.iter().any(|p| p.is_null()) {
            return (state, None);
        }
        let sb = info.UsrData.sSystemBuffer;
        let (w, h) = (sb.iWidth as usize, sb.iHeight as usize);
        let (sy, suv) = (sb.iStride[0] as usize, sb.iStride[1] as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let y = std::slice::from_raw_parts(dst[0], sy * h);
        let u = std::slice::from_raw_parts(dst[1], suv * ch);
        let v = std::slice::from_raw_parts(dst[2], suv * ch);
        let picture = Picture {
            width: w as u32,
            height: h as u32,
            y: copy_plane(y, sy, w, h),
            u: copy_plane(u, suv, cw, ch),
            v: copy_plane(v, suv, cw, ch),
        };
        (state, Some(picture))
    }
}

fn copy_plane(src: &[u8], stride: usize, width: usize, height: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(width * height);
    for row in src.chunks(stride).take(height) {
        out.extend_from_slice(&row[..width]);
    }
    out
}

/// True if the Annex B access unit carries an IDR slice (NAL type 5).
fn contains_idr(unit: &[u8]) -> bool {
    openh264::nal_units(unit).any(|nal| {
        let header = nal.iter().position(|&b| b != 0).map(|i| i + 1);
        // Skip the start code (00 00 01 or 00 00 00 01) to reach the NAL header byte.
        header.and_then(|i| nal.get(i)).is_some_and(|b| b & 0x1f == 5)
    })
}

/// Hardware variant of [`run`]: Media Foundation decodes straight into a GPU texture.
#[cfg(windows)]
pub fn run_hw(
    units: Receiver<AccessUnit>,
    slot: &Slot,
    shared: &Shared,
    gpu: &crate::hw::Gpu,
    on_picture: impl Fn(),
) -> windows::core::Result<()> {
    let mut decoder = crate::hw::Decoder::new(gpu)?;
    let mut synced = false;

    for unit in units {
        if !synced {
            if !contains_idr(&unit) {
                shared.keyframe_wanted.store(true, Ordering::Relaxed);
                continue;
            }
            synced = true;
        }
        let t0 = Instant::now();
        let show = !shared.paused.load(Ordering::Relaxed);
        let result = decoder.decode(&unit, gpu, show);
        let took = t0.elapsed().as_micros() as u64;
        let mut stats = slot.stats.lock().unwrap();
        match result {
            Ok(0) => {}
            Ok(n) => {
                shared.set_state(crate::whep::StreamState::Live);
                stats.decoded += u64::from(n);
                stats.decode_micros += took;
                if slot.fresh.swap(true, Ordering::AcqRel) {
                    stats.overwritten += 1;
                }
                drop(stats);
                on_picture();
            }
            Err(e) => {
                eprintln!("[hw] decode: {e}");
                stats.errors += 1;
                shared.keyframe_wanted.store(true, Ordering::Relaxed);
            }
        }
    }
    Ok(())
}
