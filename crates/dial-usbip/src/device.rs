//! Blackmagic "DaVinci Resolve Speed Editor" USB device emulation.
//!
//! Descriptor set mirrors the real hardware: a composite device with an
//! IAD covering a vendor-specific interface (DaVinciKeyboards driver,
//! MI_00) and a DFU runtime interface (MI_01), plus the HID interface
//! (MI_02) that carries input/output/feature reports.
//!
//! Report layouts were verified against a real device capture and the
//! KipJM/blackmacro-lib firmware.
//!
//! Interface 1 (MI_01) implements the USB DFU 1.1 runtime subset the
//! DaVinci Control Panels updater drives: GETSTATUS/GETSTATE plus
//! DETACH/CLRSTATUS/ABORT/DNLOAD, with the terminating zero-length
//! DNLOAD ending the payload download. HID reports and the feature-6
//! auth handshake stay on interface 2.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;
use tokio::sync::Notify;

pub const VID: u16 = 0x1edb;
pub const PID: u16 = 0xda0e;
pub(crate) const INTERRUPT_INTERVAL_MS: u8 = 10;

// Serial number of the real hardware (32 hex chars, sent as an ASCII
// string descriptor and as the body of feature report 8; settings.py
// STR_SERIAL in KipJM/blackmacro-lib).
const SERIAL: &str = "AA11BB22CC33DD44EE55FF6677889900";

/// Feature report 1 ("Init?" / version probe) response of the real
/// device, requested with wLength 8 (`A1 01 01 03 02 00 08 00`).
/// Captured in samples/blackmacro-lib/notebooks/hid_sequence.md under
/// "Init? (get feature 1)" RESPONSE.
const INIT_FEATURE_RESPONSE: [u8; 8] = [0x01, 0x4d, 0x02, 0x25, 0x7b, 0x01, 0x05, 0x02];

/// Environment variable naming the experimental JSON override file for
/// the firmware-update plateau probes (see `GateKey`). The file is
/// re-read on every request; no default path means no overrides.
const GATES_FILE_ENV: &str = "ULANZI_GATES_FILE";

/// Full-speed device descriptor (18 bytes) mirroring the real hardware:
/// composite (IAD) device class so Windows installs the matching driver
/// stack per interface.
pub const DEVICE_DESCRIPTOR: [u8; 18] = [
    0x12, 0x01, // bLength, bDescriptorType
    0x00, 0x02, // bcdUSB 2.00
    0xef, 0x02, 0x01, // Misc Device / IAD composite (real: 239/2/1)
    0x40, // bMaxPacketSize0
    0xdb, 0x1e, // idVendor 0x1edb
    0x0e, 0xda, // idProduct 0xda0e
    0x02, 0x01, // bcdDevice 1.02
    0x01, 0x02, 0x03, // iManufacturer, iProduct, iSerialNumber
    0x01, // bNumConfigurations
];

/// Real 308-byte HID report descriptor captured from a Speed Editor
/// (KipJM/blackmacro-lib, thanks u/Tree_tea).
pub const REPORT_DESCRIPTOR: [u8; 308] = [
    0x06, 0x00, 0xff, 0x09, 0x00, 0xa1, 0x01, 0x09, 0x01, 0xa1, 0x01, 0x85, 0x01, 0x05, 0x06, 0x15,
    0x00, 0x26, 0xff, 0x00, 0x09, 0x2a, 0x75, 0x08, 0x95, 0x04, 0xb1, 0x81, 0x09, 0x2d, 0x09, 0x2e,
    0x09, 0x2f, 0x75, 0x08, 0x95, 0x03, 0xb1, 0x81, 0xc0, 0x09, 0x08, 0xa1, 0x01, 0x85, 0x08, 0x06,
    0x07, 0xff, 0x15, 0x00, 0x26, 0xff, 0x00, 0x09, 0x00, 0x75, 0x08, 0x95, 0x20, 0xb1, 0x81, 0xc0,
    0x09, 0x02, 0xa1, 0x01, 0x85, 0x03, 0x06, 0x01, 0xff, 0x15, 0x00, 0x26, 0xff, 0x00, 0x09, 0x00,
    0x75, 0x08, 0x95, 0x01, 0x81, 0x02, 0x09, 0x01, 0x75, 0x08, 0x95, 0x04, 0x81, 0x02, 0x09, 0x02,
    0x75, 0x08, 0x95, 0x01, 0x81, 0x02, 0x09, 0x00, 0x75, 0x08, 0x95, 0x01, 0x91, 0x02, 0x09, 0x01,
    0x75, 0x08, 0x95, 0x04, 0x91, 0x02, 0x09, 0x02, 0x75, 0x08, 0x95, 0x01, 0x91, 0x02, 0xc0, 0x09,
    0x03, 0xa1, 0x01, 0x85, 0x04, 0x06, 0x02, 0xff, 0x15, 0x00, 0x26, 0xff, 0x00, 0x19, 0x00, 0x29,
    0xff, 0x75, 0x10, 0x95, 0x06, 0x81, 0x00, 0x15, 0x00, 0x25, 0x01, 0x19, 0x01, 0x29, 0x08, 0x75,
    0x01, 0x95, 0x08, 0x91, 0x02, 0xc0, 0x09, 0x06, 0xa1, 0x01, 0x85, 0x02, 0x06, 0x05, 0xff, 0x15,
    0x00, 0x25, 0x01, 0x19, 0x01, 0x29, 0x20, 0x75, 0x01, 0x95, 0x20, 0x91, 0x02, 0xc0, 0x09, 0x04,
    0xa1, 0x01, 0x85, 0x05, 0x06, 0x03, 0xff, 0x15, 0x00, 0x26, 0xff, 0x00, 0x09, 0x00, 0x75, 0x08,
    0x95, 0x01, 0xb1, 0x82, 0x09, 0x01, 0x75, 0x08, 0x95, 0x04, 0xb1, 0x82, 0x09, 0x02, 0x75, 0x08,
    0x95, 0x02, 0xb1, 0x82, 0xc0, 0x09, 0x05, 0xa1, 0x01, 0x85, 0x06, 0x06, 0x04, 0xff, 0x15, 0x00,
    0x26, 0xff, 0x00, 0x09, 0x00, 0x75, 0x08, 0x95, 0x01, 0xb1, 0x82, 0x09, 0x01, 0x75, 0x08, 0x95,
    0x08, 0xb1, 0x82, 0xc0, 0x09, 0x07, 0xa1, 0x01, 0x85, 0x07, 0x06, 0x06, 0xff, 0x15, 0x00, 0x26,
    0xff, 0x00, 0x09, 0x00, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02, 0x09, 0x01, 0x75, 0x08, 0x95, 0x01,
    0x81, 0x02, 0x09, 0x00, 0x75, 0x08, 0x95, 0x01, 0xb1, 0x02, 0x09, 0x01, 0x75, 0x08, 0x95, 0x01,
    0xb1, 0x02, 0xc0, 0xc0
];

/// Key codes (input report 4) for the transport buttons, from the real
/// device. Used by `se:key:<name>` commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
#[allow(dead_code)]
pub enum SpeedEditorKey {
    SmartInsert = 0x01,
    Append = 0x02,
    RiplOwr = 0x03,
    CloseUp = 0x04,
    PlaceOnTop = 0x05,
    SrcOwr = 0x06,
    In = 0x07,
    Out = 0x08,
    TrimIn = 0x09,
    TrimOut = 0x0a,
    Roll = 0x0b,
    SlipSrc = 0x0c,
    SlipDest = 0x0d,
    TransDur = 0x0e,
    Cut = 0x0f,
    Dis = 0x10,
    SmthCut = 0x11,
    Source = 0x1a,
    Timeline = 0x1b,
    Shtl = 0x1c,
    Jog = 0x1d,
    Scrl = 0x1e,
    Esc = 0x31,
    SyncBin = 0x1f,
    AudioLevel = 0x2c,
    FullView = 0x2d,
    Trans = 0x22,
    Split = 0x2f,
    Snap = 0x2e,
    RiplDel = 0x2b,
    Cam1 = 0x33,
    Cam2 = 0x34,
    Cam3 = 0x35,
    Cam4 = 0x36,
    Cam5 = 0x37,
    Cam6 = 0x38,
    Cam7 = 0x39,
    Cam8 = 0x3a,
    Cam9 = 0x3b,
    LiveOwr = 0x30,
    VideoOnly = 0x25,
    AudioOnly = 0x26,
    StopPlay = 0x3c,
}

/// Resolve's config key name ("shtl", "stop_play", "trim_in", ...) to a code.
pub fn key_by_name(name: &str) -> Option<u16> {
    let key = match name.trim().to_lowercase().as_str() {
        "smart_insert" | "smart_insrt" => SpeedEditorKey::SmartInsert,
        "append" | "appnd" => SpeedEditorKey::Append,
        "ripl_owr" | "riplowr" => SpeedEditorKey::RiplOwr,
        "close_up" => SpeedEditorKey::CloseUp,
        "place_on_top" => SpeedEditorKey::PlaceOnTop,
        "src_owr" | "srcowr" => SpeedEditorKey::SrcOwr,
        "in" => SpeedEditorKey::In,
        "out" => SpeedEditorKey::Out,
        "trim_in" => SpeedEditorKey::TrimIn,
        "trim_out" => SpeedEditorKey::TrimOut,
        "roll" => SpeedEditorKey::Roll,
        "slip_src" => SpeedEditorKey::SlipSrc,
        "slip_dest" => SpeedEditorKey::SlipDest,
        "trans_dur" => SpeedEditorKey::TransDur,
        "cut" => SpeedEditorKey::Cut,
        "dis" => SpeedEditorKey::Dis,
        "smth_cut" => SpeedEditorKey::SmthCut,
        "source" => SpeedEditorKey::Source,
        "timeline" => SpeedEditorKey::Timeline,
        "shtl" => SpeedEditorKey::Shtl,
        "jog" => SpeedEditorKey::Jog,
        "scrl" => SpeedEditorKey::Scrl,
        "esc" => SpeedEditorKey::Esc,
        "sync_bin" => SpeedEditorKey::SyncBin,
        "audio_level" => SpeedEditorKey::AudioLevel,
        "full_view" => SpeedEditorKey::FullView,
        "trans" => SpeedEditorKey::Trans,
        "split" => SpeedEditorKey::Split,
        "snap" => SpeedEditorKey::Snap,
        "ripl_del" => SpeedEditorKey::RiplDel,
        "cam1" => SpeedEditorKey::Cam1,
        "cam2" => SpeedEditorKey::Cam2,
        "cam3" => SpeedEditorKey::Cam3,
        "cam4" => SpeedEditorKey::Cam4,
        "cam5" => SpeedEditorKey::Cam5,
        "cam6" => SpeedEditorKey::Cam6,
        "cam7" => SpeedEditorKey::Cam7,
        "cam8" => SpeedEditorKey::Cam8,
        "cam9" => SpeedEditorKey::Cam9,
        "live_owr" => SpeedEditorKey::LiveOwr,
        "video_only" => SpeedEditorKey::VideoOnly,
        "audio_only" => SpeedEditorKey::AudioOnly,
        "stop_play" | "play" => SpeedEditorKey::StopPlay,
        _ => return None,
    };
    Some(key as u16)
}

/// Jog mode byte Resolve programs via feature 5 (and output report 3).
const RELATIVE: u8 = 0;
/// Relative position deltas used by Resolve for both JOG and SCRL.
const RELATIVE_FINE: u8 = 2;
const ABSOLUTE_DEADZERO: u8 = 3;
const JOG_LED: u8 = 0x01;
/// Resolve treats JOG and SCRL differently despite using the same wire mode.
/// SpeedEditorStudio's USB captures measured about 20,500 units per JOG frame.
const JOG_UNITS_PER_DETENT: i64 = 20_500;

/// Absolute-mode wheel range on the real device: -4096..=4096 counts
/// (half a turn at 8192 counts/turn ≈ 12 detents of 341 counts).
const JOG_ABS_MAX: i32 = 4096;
const JOG_ABS_MIN: i32 = -4096;
/// Dead-zero half-range in absolute-deadzero mode.
const JOG_DEADZERO: i32 = 300;

// ---------- Jog wheel physics ----------
//
// The real Speed Editor search dial is a free-spinning, inertia-damped
// wheel on an 8192 counts/turn encoder (jog.py, hid_keys.py). Slow
// scrubbing is "driven": the shaft follows the finger detent-for-
// detent. A flick couples momentum into the wheel; once the finger
// leaves, angular velocity decays exponentially and the wheel coasts.
// Report 3 goes out on every host interrupt-IN poll, so the per-poll
// delta is naturally proportional to wheel speed like the hardware.

/// Shaft advance per physical detent while driven in the relative
/// modes: ~23 counts ≈ 360 detents/turn on the real wheel. Keeps
/// frame-accurate scrubbing.
const JOG_COUNTS_PER_DETENT: f64 = 23.0;
/// Shaft advance per physical detent in the absolute modes. The real
/// wheel's encoder is 8192 counts/turn; mapped onto the D100H dial's
/// ~24 detents/turn that is 8192/24 ≈ 341 counts/detent. A driven
/// detent therefore clears the protocol's ±300 dead band immediately,
/// where the 23-count relative step would stay inside it.
const JOG_ABS_COUNTS_PER_DETENT: f64 = 341.0;
/// Windowed detent rate (detents/s) above which a run counts as a
/// flick and starts coupling momentum into the flywheel. The rate is
/// measured over a sliding window, not per-pair dt: BLE coalescing
/// flattens fast turns into plateaus (or same-ms bursts). The real
/// D100H tops out at ~8-17 detents/s even at a full-speed spin —
/// host-arrival intervals run 60-130ms with jitter — so the onset
/// sits at 8 detents/s: a full-speed turn clears it and enters flick
/// coupling, while a slow, precise scrub (<=6 detents/s) stays purely
/// driven at its mode's step (23 counts relative, 341 absolute).
const FLICK_ONSET_RATE: f64 = 8.0;
/// Sliding window (ms) for the detent-rate estimate. Wide enough to
/// average out BLE batching (backlogs arriving on one millisecond or
/// as ~30ms plateaus), narrow enough to re-arm quickly when a flick
/// ends. At 250ms a 40ms-cadence turn keeps ~7 samples in-window.
const RATE_WINDOW_MS: u64 = 250;
/// Consecutive fast detents needed for full flick coupling. The kick
/// ramps linearly over this many detents (~80ms at a hard flick), so
/// an accidental quick twitch barely spins the wheel while a real
/// flick reaches full speed.
const FLICK_SPINUP_DETENTS: f64 = 8.0;
/// Momentum kick per fast detent at full coupling, scaled by detent
/// cadence: Δω = DETENT_IMPULSE_PER_RATE × rate (counts/s of ω).
/// Steady state balances impulses against exponential decay:
/// ω_ss = τ·K·rate² = 0.35·156·rate² = 54.6·rate² counts/s. At the
/// D100H's BLE-limited plateau of ~16 detents/s that is ≈14k counts/s
/// ≈ 1.7 rev/s — the lower-to-middle part of the real Speed Editor's
/// flick band (cf. settings.py JOG_BIGROTATE_AMOUNT=8000 per report:
/// thousands of counts per report is normal on real hardware). Above
/// ~27 detents/s the response saturates at OMEGA_MAX.
const DETENT_IMPULSE_PER_RATE: f64 = 156.0;
/// Decay between arriving detents. Keep a full 150 ms of normal decay
/// to cover the usual 60–130 ms BLE gaps during a fast turn.
const SPIN_DOWN_TAU: f64 = 0.35;
const COAST_GRACE_MS: u64 = 150;
/// Stronger damping once the dial has gone quiet.
const IDLE_SPIN_DOWN_TAU: f64 = 0.25;
/// Wheel speed ceiling: 40k counts/s ≈ 4.9 rev/s at 8192 counts/turn —
/// the top of the real search dial's flick range.
const OMEGA_MAX: f64 = 40_000.0;
/// |ω| below this (counts/s) is "stopped": <0.25 count per typical 8ms
/// poll. Snapping ends the report stream like a wheel at rest and
/// parks the position on the last emitted count.
const OMEGA_STOP: f64 = 30.0;
/// Silence (ms) after which the next detent starts a fresh flick run:
/// the window and the coupling ramp are reset so stale history cannot
/// leak into the rate estimate.
const FLICK_GAP_RESET_MS: u64 = 500;

/// ULANZI_JOG_DEBUG (any value) enables per-detent and per-report
/// physics traces on stderr, for data-driven tuning against real
/// hardware captures.
static JOG_DEBUG: LazyLock<bool> = LazyLock::new(|| std::env::var_os("ULANZI_JOG_DEBUG").is_some());

/// ULANZI_JOG_DEBUG also traces the DFU download: one stderr line per
/// DNLOAD block (block number, length, first bytes) so the USBIP pcap
/// can be correlated with the updater's progress.
static DFU_DEBUG: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("ULANZI_JOG_DEBUG").is_some());

/// Virtual flywheel behind report 3: position and angular velocity,
/// integrated when a detent arrives and at every host poll.
#[derive(Debug, Default)]
struct Wheel {
    /// Shaft position in counts (8192/turn, unbounded).
    pos: f64,
    /// Angular velocity in counts/s; 0 = wheel at rest.
    vel: f64,
    /// Timestamp (device clock ms) of the last physics step.
    t_ms: u64,
    /// Recent detent events (t_ms, ticks) for the windowed rate
    /// estimate; entries older than RATE_WINDOW_MS are evicted.
    hist: VecDeque<(u64, i32)>,
    /// Timestamp of the last detent, for the gap reset.
    last_detent_ms: Option<u64>,
    /// Consecutive detents above FLICK_ONSET_RATE (coupling ramp).
    fast_detents: u32,
    /// Position reported to the host, whole counts — jog.py's
    /// `last_angle`: deltas are `int(pos) - last_angle`.
    reported_pos: i64,
    /// Emit report 3 on the next poll (the old `jog_dirty` semantics).
    dirty: bool,
}

impl Wheel {
    /// Advance the flywheel to `now_ms`: coasting integrates position
    /// with the exact exponential-decay integral and decays ω.
    fn integrate(&mut self, now_ms: u64) {
        let from_ms = self.t_ms;
        self.t_ms = now_ms;
        if self.vel == 0.0 || now_ms <= from_ms {
            return;
        }
        let idle_from_ms = self.last_detent_ms.unwrap_or(from_ms) + COAST_GRACE_MS;
        if from_ms < idle_from_ms {
            self.decay(now_ms.min(idle_from_ms) - from_ms, SPIN_DOWN_TAU);
        }
        if now_ms > idle_from_ms {
            self.decay(now_ms - from_ms.max(idle_from_ms), IDLE_SPIN_DOWN_TAU);
        }
        if self.vel.abs() < OMEGA_STOP {
            // Wheel parked: drop the sub-count residue so the reported
            // stream stays exactly consistent with the position.
            self.vel = 0.0;
            self.pos = self.reported_pos as f64;
        }
    }

    fn decay(&mut self, dt_ms: u64, tau: f64) {
        // Exact integral of v*e^(-t/τ): pos += v₀·τ·(1 - e^(-dt/τ)).
        let decay = (-(dt_ms as f64) / (1000.0 * tau)).exp();
        self.pos += self.vel * tau * (1.0 - decay);
        self.vel *= decay;
    }

    /// Detent rate (detents/s) over the last RATE_WINDOW_MS, from the
    /// event history. N events spanning `span` ms imply N-1 intervals
    /// plus one mean interval before the first, i.e. an effective
    /// window of `span + span/(N-1)` ms — so rate = Σ|ticks|·1000 /
    /// (span + mean_interval), robust to irregular spacing. BLE
    /// coalescing (a whole backlog on one millisecond) yields span 0:
    /// the rate is unknowable until the next batch, so the estimate
    /// returns 0 rather than guessing infinity.
    fn window_rate(&self) -> f64 {
        let n = self.hist.len();
        if n < 2 {
            return 0.0;
        }
        let span = self.hist.back().unwrap().0 - self.hist.front().unwrap().0;
        if span == 0 {
            return 0.0;
        }
        let ticks: i64 = self.hist.iter().map(|&(_, t)| t.abs() as i64).sum();
        let eff_ms = span as f64 + span as f64 / (n - 1) as f64;
        ticks as f64 * 1000.0 / eff_ms
    }

    /// One dial detent (±1). Slow arrival = driven step; a sustained
    /// fast run is a flick that also kicks the flywheel.
    /// `counts_per_detent` is the mode's driven shaft advance (23 in
    /// the relative modes, 341 in the absolute modes); the impulse and
    /// coupling path is identical for every mode.
    fn detent(&mut self, ticks: i32, counts_per_detent: f64, now_ms: u64) {
        self.integrate(now_ms);
        if self
            .last_detent_ms
            .is_some_and(|prev| now_ms.saturating_sub(prev) > FLICK_GAP_RESET_MS)
        {
            // Long silence: fresh run — drop stale window history and
            // the coupling ramp so the next estimate starts clean.
            self.hist.clear();
            self.fast_detents = 0;
        }
        while self
            .hist
            .front()
            .is_some_and(|&(t, _)| now_ms.saturating_sub(t) > RATE_WINDOW_MS)
        {
            self.hist.pop_front();
        }
        self.hist.push_back((now_ms, ticks));
        let rate = self.window_rate();
        self.step_at_rate(ticks, rate, counts_per_detent);
        if *JOG_DEBUG {
            eprintln!(
                "[jog] t={}ms ticks={} win_rate={:.1}/s fast={} vel={:.0}",
                now_ms, ticks, rate, self.fast_detents, self.vel
            );
        }
        self.last_detent_ms = Some(now_ms);
        self.dirty = true;
    }

    /// Driven step plus flick coupling at the windowed detent rate:
    /// a fast run kicks the flywheel (coupling ramps over the first
    /// FLICK_SPINUP_DETENTS detents) while the driven step fades out,
    /// so counts are never double-counted.
    fn step_at_rate(&mut self, ticks: i32, rate: f64, counts_per_detent: f64) {
        if rate >= FLICK_ONSET_RATE {
            self.fast_detents = self.fast_detents.saturating_add(1);
        } else {
            self.fast_detents = 0;
        }
        let coupling = (self.fast_detents as f64 / FLICK_SPINUP_DETENTS).min(1.0);
        if coupling > 0.0 && ticks != 0 {
            let impulse = DETENT_IMPULSE_PER_RATE * rate * ticks as f64 * coupling;
            self.vel = (self.vel + impulse).clamp(-OMEGA_MAX, OMEGA_MAX);
        }
        self.pos += ticks as f64 * counts_per_detent * (1.0 - coupling);
    }
}

/// jog.py get_wrapped_angle: fold into [MIN_VAL, MAX_VAL) = -4096..4096.
fn wrap_jog_angle(pos: f64) -> f64 {
    let range = (JOG_ABS_MAX - JOG_ABS_MIN) as f64;
    (pos - JOG_ABS_MIN as f64).rem_euclid(range) + JOG_ABS_MIN as f64
}

/// Authentication state machine (KipJM/blackmacro-lib pico/modules/auth.py).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum AuthStage {
    /// Stage 0 doubles as "send challenge": a GET here returns our
    /// own challenge for the PC to solve.
    Unauthenticated = 0,
    /// PC's challenge received and solved, our answer ready to GET.
    SendAnswer = 2,
    /// Handshake complete.
    Authenticated = 4,
}

/// USB DFU 1.1 runtime states modelled on interface 1 (MI_01). Only
/// the subset the Resolve updater distinguishes is represented; the
/// `bState` numbers are the spec's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum DfuState {
    /// dfuIDLE(2): ready for DNLOAD. The updater requires exactly this
    /// state before streaming and treats a return to it as success.
    Idle = 2,
    /// dfuDNLOAD-IDLE(5): a payload block was accepted. The updater
    /// polls GETSTATUS after every non-empty DNLOAD and requires 5.
    DnLoadIdle = 5,
    /// dfuMANIFEST(7): the terminating ZLP ended the download. Reported
    /// once, then the device reads back as dfuIDLE (firmware validated,
    /// app restarted) without the spec's USB reset.
    Manifest = 7,
}

#[derive(Clone, Debug)]
pub struct SpeedEditorState {
    pub stage: u8,
    pub jog_mode: u8,
    pub leds: u32,
    pub jog_leds: u8,
    pub held_keys: Vec<u16>,
    pub charging: bool,
    pub level: u8,
}

impl Default for SpeedEditorState {
    fn default() -> Self {
        Self {
            stage: AuthStage::Unauthenticated as u8,
            jog_mode: RELATIVE,
            leds: 0,
            jog_leds: 0,
            held_keys: Vec::new(),
            charging: false,
            level: 100,
        }
    }
}

struct State {
    attached: bool,
    stage: AuthStage,
    /// Our own challenge the PC must solve (auth.py pc_solv_challenge).
    pc_challenge: u64,
    /// Expected answer: pc_solve_challenge(pc_challenge).
    pc_answer: u64,
    /// Our answer to the PC's challenge (kbd_solve_challenge).
    kbd_answer: u64,
    /// Bump counter mixed into challenge entropy (no extra deps).
    auth_counter: u64,
    /// Test-injected challenge consumed by the next `reset_auth`.
    pinned_challenge: Option<u64>,
    jog_mode: u8,
    /// Virtual flywheel behind report 3 (position, velocity, timing).
    wheel: Wheel,
    /// Pinned test clock (ms); `None` = wall clock from `Inner::t0`.
    clock_ms: Option<u64>,
    leds: u32,
    jog_leds: u8,
    held: [u16; 6],
    key_reports: VecDeque<[u16; 6]>,
    charging: bool,
    level: u8,
    battery_dirty: bool,
    /// DFU runtime state on interface 1 (MI_01).
    dfu_state: DfuState,
    /// Next DNLOAD block number (last accepted wValue + 1).
    dfu_next_block: u16,
}

impl Default for State {
    fn default() -> Self {
        Self {
            attached: false,
            stage: AuthStage::Unauthenticated,
            pc_challenge: 0,
            pc_answer: 0,
            kbd_answer: 0,
            auth_counter: 0,
            pinned_challenge: None,
            jog_mode: RELATIVE,
            wheel: Wheel::default(),
            clock_ms: None,
            leds: 0,
            jog_leds: 0,
            held: [0; 6],
            key_reports: VecDeque::new(),
            charging: false,
            level: 100,
            battery_dirty: false,
            dfu_state: DfuState::Idle,
            dfu_next_block: 0,
        }
    }
}

impl State {
    fn set_key(&mut self, code: u16, down: bool) -> bool {
        if code == 0 || (down && self.held.contains(&code)) {
            return false;
        }
        let current = if down { 0 } else { code };
        let Some(slot) = self.held.iter_mut().find(|key| **key == current) else {
            return false;
        };
        *slot = if down { code } else { 0 };
        self.key_reports.push_back(self.held);
        true
    }
}

struct Inner {
    state: Mutex<State>,
    /// Fires when there is new input data so a parked interrupt-IN URB
    /// completes as soon as the emulated device has something to say.
    input_ready: Notify,
    /// Epoch for the device clock (`Instant::now()` at construction).
    t0: Instant,
}

/// Shared handle: the engine queues input events, the usbip server drains
/// them as the host polls the interrupt-IN endpoint.
#[derive(Clone)]
pub struct SpeedEditor {
    inner: Arc<Inner>,
    /// Experimental probe overrides from `ULANZI_GATES_FILE`; `None`
    /// means no file is configured and the fixed/stall behavior stands.
    gates: Option<PathBuf>,
}

impl Default for SpeedEditor {
    fn default() -> Self {
        Self::new()
    }
}

impl SpeedEditor {
    pub fn new() -> Self {
        // An empty value counts as unset: clearing the variable must
        // restore the default behavior, not make every probe fail.
        let gates = std::env::var_os(GATES_FILE_ENV)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        Self::with_gates(gates)
    }

    /// Constructor with an explicit gates file: production `new`
    /// resolves `ULANZI_GATES_FILE`, tests point at a temp file so the
    /// process environment is never touched.
    fn with_gates(gates: Option<PathBuf>) -> Self {
        let dev = Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State::default()),
                input_ready: Notify::new(),
                t0: Instant::now(),
            }),
            gates,
        };
        // auth.py __init__ -> reset(): mint the first challenge.
        dev.reset_auth(&mut dev.inner.state.lock().unwrap());
        dev
    }

    /// Device clock in milliseconds; pinned in tests via `clock_ms`.
    fn now_ms(&self, s: &State) -> u64 {
        s.clock_ms
            .unwrap_or_else(|| self.inner.t0.elapsed().as_millis() as u64)
    }

    /// Pin the device clock (test only: deterministic physics).
    #[cfg(test)]
    fn set_clock_ms(&self, ms: u64) {
        self.inner.state.lock().unwrap().clock_ms = Some(ms);
    }

    /// Advance the pinned device clock (test only).
    #[cfg(test)]
    fn advance_clock_ms(&self, ms: u64) {
        let mut s = self.inner.state.lock().unwrap();
        let cur = s.clock_ms.unwrap_or(0);
        s.clock_ms = Some(cur + ms);
    }

    /// Pin the challenge the next `reset_auth` mints (test only:
    /// deterministic handshake vectors).
    #[cfg(test)]
    fn set_pinned_challenge(&self, challenge: u64) {
        self.inner.state.lock().unwrap().pinned_challenge = Some(challenge);
    }

    /// Current wheel position (test only, for physics assertions).
    #[cfg(test)]
    fn wheel_pos(&self) -> f64 {
        self.inner.state.lock().unwrap().wheel.pos
    }

    /// Next expected DNLOAD block number (test only, for DFU bookkeeping).
    #[cfg(test)]
    fn dfu_next_block(&self) -> u16 {
        self.inner.state.lock().unwrap().dfu_next_block
    }

    /// Apply a host-programmed jog mode like jog.py set_output_report:
    /// relative modes wrap the angle into ±4096, absolute modes reset
    /// it to zero; either way the delta base and the wheel's spin are
    /// reset and a fresh report is emitted.
    fn set_jog_mode(&self, s: &mut State, mode: u8) {
        let now = self.now_ms(s);
        s.wheel.integrate(now);
        s.jog_mode = mode;
        s.wheel.pos = match mode {
            RELATIVE | RELATIVE_FINE => wrap_jog_angle(s.wheel.pos),
            _ => 0.0,
        };
        s.wheel.reported_pos = s.wheel.pos.round() as i64;
        s.wheel.vel = 0.0;
        s.wheel.hist.clear();
        s.wheel.last_detent_ms = None;
        s.wheel.fast_detents = 0;
        s.wheel.dirty = true;
    }

    /// auth.py reset(): drop back to stage 0 and mint a fresh challenge
    /// for the PC to solve, keeping the answer we will check its
    /// 06 03 response against. Called on SET feature 6 stage 0, on
    /// wrong-order writes, at construction, and on detach.
    fn reset_auth(&self, s: &mut State) {
        s.stage = AuthStage::Unauthenticated;
        s.kbd_answer = 0;
        let challenge = match s.pinned_challenge.take() {
            Some(c) => c,
            None => {
                // Cheap nonce entropy (no extra deps): construction-
                // epoch nanos xor a bumping counter — uniqueness is
                // all the dance needs.
                s.auth_counter = s.auth_counter.wrapping_add(1);
                self.inner.t0.elapsed().as_nanos() as u64
                    ^ s.auth_counter.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            }
        };
        s.pc_challenge = challenge;
        s.pc_answer = pc_solve_challenge(challenge);
    }

    pub fn attached(&self) -> bool {
        self.inner.state.lock().unwrap().attached
    }

    pub fn attach(&self) -> bool {
        let mut s = self.inner.state.lock().unwrap();
        let was = s.attached;
        s.attached = true;
        !was
    }

    pub fn detach(&self) {
        let mut s = self.inner.state.lock().unwrap();
        *s = State::default();
        // Fresh power-up: mint a new auth challenge.
        self.reset_auth(&mut s);
    }

    pub fn authenticated(&self) -> bool {
        self.inner.state.lock().unwrap().stage == AuthStage::Authenticated
    }

    pub fn snapshot(&self) -> SpeedEditorState {
        let s = self.inner.state.lock().unwrap();
        SpeedEditorState {
            stage: s.stage as u8,
            jog_mode: s.jog_mode,
            leds: s.leds,
            jog_leds: s.jog_leds,
            held_keys: s.held.iter().copied().filter(|&k| k != 0).collect(),
            charging: s.charging,
            level: s.level,
        }
    }

    // ---------- Input queue (app -> device -> host interrupt-IN) ----------

    /// Queue one dial detent (`ticks` = ±1). The device measures the
    /// inter-detent cadence itself: slow turns drive the shaft one
    /// quantum per detent, a sustained fast run winds up the flywheel,
    /// which keeps coasting (and reporting) after the detents stop.
    pub fn queue_jog(&self, ticks: i32) {
        let mut s = self.inner.state.lock().unwrap();
        let now = self.now_ms(&s);
        // Absolute modes move a physical angle on the 8192 counts/turn
        // encoder (one detent = 8192/~24 ≈ 341 counts), so their angle
        // clears the ±300 dead band on the first detent; the relative
        // modes keep the fine 23-count scrub. Only the driven step
        // scales — the flick impulse/coupling path is untouched.
        let counts_per_detent = match s.jog_mode {
            RELATIVE_FINE | ABSOLUTE_DEADZERO => JOG_ABS_COUNTS_PER_DETENT,
            _ => JOG_COUNTS_PER_DETENT,
        };
        s.wheel.detent(ticks, counts_per_detent, now);
        drop(s);
        self.inner.input_ready.notify_one();
    }

    /// Queue a key transition and preserve its resulting state for the next poll.
    pub fn queue_key(&self, code: u16, down: bool) {
        let changed = self.inner.state.lock().unwrap().set_key(code, down);
        if changed {
            self.inner.input_ready.notify_one();
        }
    }

    /// Tap a key (press + release in one logical action): emits the two
    /// report-4 transitions back to back.
    pub fn tap_key(&self, code: u16) {
        let mut s = self.inner.state.lock().unwrap();
        if s.set_key(code, true) {
            s.set_key(code, false);
            drop(s);
            self.inner.input_ready.notify_one();
        }
    }

    /// Wake the URB loop when it is parked on an empty queue.
    pub fn poke(&self) {
        self.inner.input_ready.notify_one();
    }

    // ---------- Device side (usbip server) ----------

    /// Wait for queued input to flush or new input to arrive.
    pub async fn wait_input(&self) {
        self.inner.input_ready.notified().await;
    }

    /// Build the next input report if any is pending. Returns the full
    /// report payload *including* the report ID byte, in wire order.
    /// Consumes the next queued key state or the accumulated wheel delta.
    pub fn take_input_report(&self) -> Option<Vec<u8>> {
        let mut s = self.inner.state.lock().unwrap();
        // The real device answers post-auth battery state first.
        if s.battery_dirty {
            s.battery_dirty = false;
            // Report 7 is report-id + charging + level = 3 bytes on the
            // wire (real descriptor: two 1-byte inputs). No trailing pad.
            let mut r = Vec::with_capacity(3);
            r.push(0x07); // report 7: battery
            r.push(if s.charging { 1 } else { 0 });
            r.push(s.level);
            return Some(r);
        }
        if let Some(held) = s.key_reports.pop_front() {
            let mut r = Vec::with_capacity(13);
            r.push(0x04);
            for k in held {
                r.extend_from_slice(&k.to_le_bytes());
            }
            // Report 4 is id + 6 keys ×2 bytes = 13 bytes (descriptor
            // declares six 16-bit inputs; the old trailing zero broke
            // the interrupt-pipe framing).
            return Some(r);
        }
        // Report 3 while the wheel has something to say: a queued
        // detent (`dirty`) or a flywheel still spinning. Coasting keeps
        // emitting per-poll deltas that decay with ω, like the real
        // device reporting wheel speed every interrupt-IN poll.
        let now = self.now_ms(&s);
        s.wheel.integrate(now);
        if s.wheel.dirty || s.wheel.vel != 0.0 {
            s.wheel.dirty = false;
            let mut r = Vec::with_capacity(7);
            r.push(0x03); // report 3: wheel
            r.push(s.jog_mode);
            // jog.py get_report_data: the value is `angle - last_angle`
            // in relative modes and the raw angle in absolute modes
            // (deadzero maps only the dead band to 0). `angle` is an
            // integer on the real device, so deltas quantize to whole
            // counts — unclamped i32, a flick can exceed ±4096.
            let int_pos = s
                .wheel
                .pos
                .round()
                .clamp(i32::MIN as f64, i32::MAX as f64) as i64;
            let value = match s.jog_mode {
                RELATIVE | RELATIVE_FINE => {
                    let delta = int_pos - s.wheel.reported_pos;
                    let value = if s.jog_mode == RELATIVE_FINE && s.jog_leds == JOG_LED {
                        delta * JOG_UNITS_PER_DETENT / JOG_ABS_COUNTS_PER_DETENT as i64
                    } else {
                        delta
                    };
                    value.clamp(i32::MIN as i64, i32::MAX as i64) as i32
                }
                ABSOLUTE_DEADZERO if int_pos.abs() < JOG_DEADZERO as i64 => 0,
                _ => int_pos.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            };
            if *JOG_DEBUG {
                eprintln!("[jog] report mode={} value={}", s.jog_mode, value);
            }
            // last_angle = angle: the delta base tracks emitted reports.
            s.wheel.reported_pos = int_pos;
            r.extend_from_slice(&value.to_le_bytes());
            // The physical Speed Editor sends 0xff in USB report 3.
            r.push(0xff);
            return Some(r);
        }
        None
    }

    /// Control-request handling on endpoint 0. `setup` = 8-byte setup
    /// packet; `data` = payload of an OUT data stage (or empty for IN
    /// requests). Returns the reply bytes or a stall.
    pub fn control(&self, setup: u64, data: &[u8]) -> ControlReply {
        let gates = self.gates.as_deref();
        let bm_request_type = setup as u8;
        let request = (setup >> 8) as u8;
        let value = ((setup >> 16) & 0xffff) as u16;
        let index = ((setup >> 32) & 0xffff) as u16;
        let length = ((setup >> 48) & 0xffff) as u16;

        let dir_in = bm_request_type & 0x80 != 0;
        let req_type = (bm_request_type >> 5) & 0x03;
        if req_type == 0 {
            // Standard requests
            match request {
                // GET_DESCRIPTOR
                0x06 if dir_in => {
                    let dtype = (value >> 8) as u8;
                    let dindex = (value & 0xff) as u8;
                    return match dtype {
                        0x01 => ControlReply::Data(DEVICE_DESCRIPTOR.to_vec()),
                        0x02 => ControlReply::Data(configuration_descriptor().to_vec()),
                        0x03 => string_descriptor(dindex).map(ControlReply::Data).unwrap_or(ControlReply::Stall),
                        0x22 => ControlReply::Data(REPORT_DESCRIPTOR.to_vec()),
                        _ => ControlReply::Stall,
                    };
                }
                // SET_IDLE (0x0B), SET_ADDRESS etc. -> accept silently
                _ => return ControlReply::Data(vec![]),
            }
        }
        // Vendor GET used by the firmware-update plateau. Only the exact
        // gates-file probe answers; all other vendor requests still stall.
        if req_type == 2 && bm_request_type == 0xC0 && request == 0x08 {
            return match GateKey::from_setup(bm_request_type, request, value, index) {
                Some(key) => gate_reply(gates, key, length),
                None => ControlReply::Stall,
            };
        }
        // Class requests. Interface 1 is the DFU runtime function:
        // every class request addressed there is DFU, never HID.
        // Handling it here also retires the old `getidle` gate:
        // A1 03 0000 0001 is DFU_GETSTATUS.
        if req_type != 1 {
            return ControlReply::Stall;
        }
        if index == 0x0001 {
            return self.dfu_control(bm_request_type, request, value, data);
        }
        let report_type = (value >> 8) as u8;
        let report_id = (value & 0xff) as u8;
        match (request, dir_in) {
            // SET_REPORT -> output/feature payload in `data`
            (0x09, false) => self.set_report(report_type, report_id, data),
            // GET_REPORT -> input/feature value. Feature 1 reads the
            // gates file immediately before answering so a `feature1`
            // override replaces the captured init response; the raw
            // input report 0 is a fallback probe. Installed HID reports
            // keep priority.
            (0x01, true) => {
                if report_type == 3 && report_id == 0x01 {
                    return feature1_reply(gates, length);
                }
                match self.get_report(report_type, report_id) {
                    ControlReply::Stall => {
                        match GateKey::from_setup(bm_request_type, request, value, index) {
                            Some(key) => gate_reply(gates, key, length),
                            None => ControlReply::Stall,
                        }
                    }
                    reply => reply,
                }
            }
            // GET_STATUS probe (firmware-update plateau): exact setup only.
            (0x00, true) if bm_request_type == 0xA1 && value == 0 && index == 0 => {
                match GateKey::from_setup(bm_request_type, request, value, index) {
                    Some(key) => gate_reply(gates, key, length),
                    None => ControlReply::Stall,
                }
            }
            _ => ControlReply::Stall,
        }
    }

    /// USB DFU 1.1 class requests on the runtime interface (MI_01,
    /// wIndex 1). The updater's pre-flight (DaVinciKeyboards.dll
    /// FUN_18004C410) and payload download (FUN_18004C6C0) both speak
    /// this protocol:
    ///
    /// * GETSTATUS must report bStatus=OK and bState=dfuIDLE (2)
    ///   before the stream starts; the decompiled check reads bState
    ///   at status byte offset 4 (`cmpb $2, [status+4]`).
    /// * after every non-empty DNLOAD the updater polls GETSTATUS and
    ///   requires bState=dfuDNLOAD-IDLE (5).
    /// * the terminating zero-length DNLOAD ends the payload. The
    ///   download routine polls GETSTATUS after that ZLP and treats
    ///   bState=2 as success, so dfuMANIFEST (7) is reported once and
    ///   then reads back as dfuIDLE (validation + app restart). The
    ///   spec's dfuMANIFEST-WAIT-RESET (8) is deliberately skipped: it
    ///   asks the host for a USB reset, which a usbip-attached emulator
    ///   cannot perform.
    ///
    /// Every class request on wIndex 1 is answered here, so the HID
    /// report path (wIndex 2) can never see DFU traffic.
    fn dfu_control(&self, bm: u8, request: u8, value: u16, data: &[u8]) -> ControlReply {
        let mut s = match self.inner.state.lock() {
            Ok(s) => s,
            Err(_) => return ControlReply::Stall,
        };
        match (bm, request) {
            // DFU_GETSTATUS: bStatus(1) + bwPollTimeout(3, LE) +
            // bState(1) + iString(1).
            (0xA1, 0x03) => ControlReply::Data(dfu_status_reply(take_dfu_state(&mut s))),
            // DFU_GETSTATE: the bare bState byte.
            (0xA1, 0x05) => ControlReply::Data(vec![take_dfu_state(&mut s) as u8]),
            // DFU_DNLOAD: a payload block, or the terminating ZLP.
            (0x21, 0x01) => {
                if data.is_empty() {
                    s.dfu_state = DfuState::Manifest;
                    if *DFU_DEBUG {
                        eprintln!("[dfu] zlp block={} -> manifest", value);
                    }
                } else {
                    s.dfu_next_block = value.wrapping_add(1);
                    s.dfu_state = DfuState::DnLoadIdle;
                    if *DFU_DEBUG {
                        let first8 = &data[..data.len().min(8)];
                        eprintln!(
                            "[dfu] block={} len={} first8={:02x?}",
                            value,
                            data.len(),
                            first8
                        );
                    }
                }
                ControlReply::Data(vec![])
            }
            // DFU_DETACH / DFU_CLRSTATUS / DFU_ABORT: back to idle and
            // drop the block bookkeeping for the next download.
            (0x21, 0x00) | (0x21, 0x04) | (0x21, 0x06) => {
                if *DFU_DEBUG {
                    let name = match request {
                        0x04 => "clearstatus",
                        0x06 => "abort",
                        _ => "detach",
                    };
                    eprintln!("[dfu] {name} value={value}");
                }
                s.dfu_state = DfuState::Idle;
                s.dfu_next_block = 0;
                ControlReply::Data(vec![])
            }
            _ => ControlReply::Stall,
        }
    }

    /// Interrupt-OUT endpoint reports: payload[0] is the report ID, the
    /// rest feeds the same handler as control SET_REPORT output writes
    /// (LED masks, wheel mode). Returns whether the report was accepted.
    pub fn control_output(&self, data: &[u8]) -> bool {
        let mut s = match self.inner.state.lock() {
            Ok(s) => s,
            Err(_) => return false,
        };
        if !s.attached {
            return false;
        }
        self.set_output_report(&mut s, data)
    }

    fn set_output_report(&self, s: &mut State, data: &[u8]) -> bool {
        match data {
            [0x02, a, b, c, d, ..] => {
                s.leds = u32::from_le_bytes([*a, *b, *c, *d]);
                if *JOG_DEBUG {
                    eprintln!("[hid] key LEDs={:#010x}", s.leds);
                }
            }
            [0x03, mode, ..] => self.set_jog_mode(s, *mode),
            [0x04, mask, ..] => {
                s.jog_leds = *mask;
                if *JOG_DEBUG {
                    eprintln!("[hid] jog LEDs={mask:#04x}");
                }
            }
            _ => return false,
        }
        true
    }

    fn set_report(&self, rtype: u8, rid: u8, data: &[u8]) -> ControlReply {
        if rtype != 2 && rtype != 3 {
            return ControlReply::Stall;
        }
        let mut s = match self.inner.state.lock() {
            Ok(s) => s,
            Err(_) => return ControlReply::Stall,
        };
        match (rtype, rid) {
            // Feature 0x05: jog mode parameters [id, mode, speed, deadzone]
            (3, 0x05) => {
                if data.len() >= 2 {
                    self.set_jog_mode(&mut s, data[1]);
                }
                ControlReply::Data(vec![])
            }
            (2, _) if data.first() == Some(&rid) && self.set_output_report(&mut s, data) => {
                ControlReply::Data(vec![])
            }
            // Feature 0x06: auth state machine, ported from auth.py
            // AuthenticationModule.set_feature_report. Payload =
            // [0x06, stage, u64 LE]; wrong-order writes stall and
            // reset like the reference.
            (3, 0x06) => {
                if data.first().copied() != Some(0x06) {
                    return ControlReply::Stall;
                }
                let payload = |d: &[u8]| -> u64 {
                    let mut b = [0u8; 8];
                    let n = d.len().saturating_sub(2).min(8);
                    b[..n].copy_from_slice(&d[2..2 + n]);
                    u64::from_le_bytes(b)
                };
                match data.get(1).copied().unwrap_or(0xff) {
                    // Stage 0: Resolve's reset — regenerate our
                    // challenge whatever the current stage.
                    0x00 => self.reset_auth(&mut s),
                    // Stage 1: Resolve's challenge — solve it, answer
                    // goes out on the following GET.
                    0x01 => {
                        if s.stage != AuthStage::Unauthenticated {
                            self.reset_auth(&mut s);
                            return ControlReply::Stall;
                        }
                        s.kbd_answer = kbd_solve_challenge(payload(data));
                        s.stage = AuthStage::SendAnswer;
                    }
                    // Stages 2/4 travel keyboard -> PC; Resolve never
                    // SETs them.
                    0x02 | 0x04 => return ControlReply::Stall,
                    // Stage 3: Resolve's answer. auth.py's pc_solve is
                    // era-specific: Resolve 21 computes different answers
                    // than the captured-era tables, and per the reference
                    // ("doesn't actually impact if the device functions"),
                    // verifying the host has no functional effect — accept
                    // any well-formed answer to complete the handshake.
                    0x03 => {
                        if s.stage != AuthStage::SendAnswer {
                            self.reset_auth(&mut s);
                            return ControlReply::Stall;
                        }
                        s.stage = AuthStage::Authenticated;
                        // Queue the post-auth battery report.
                        s.battery_dirty = true;
                    }
                    _ => return ControlReply::Stall,
                }
                ControlReply::Data(vec![])
            }
            _ => ControlReply::Stall,
        }
    }

    fn get_report(&self, rtype: u8, rid: u8) -> ControlReply {
        let s = match self.inner.state.lock() {
            Ok(s) => s,
            Err(_) => return ControlReply::Stall,
        };
        match (rtype, rid) {
            // Feature 0x01: init/version probe (wLength 8). The real
            // device answers with the captured fixed bytes — not the
            // serial (hid_sequence.md, "Init? get feature 1").
            (3, 0x01) => ControlReply::Data(INIT_FEATURE_RESPONSE.to_vec()),
            // Feature 0x05: jog mode echo [id, mode, 0, 0, 0, 0]
            (3, 0x05) => ControlReply::Data(vec![0x05, s.jog_mode, 0x00, 0x00, 0x00, 0x00, 0x00]),
            // Feature 0x06: auth handshake (auth.py get_feature_report).
            // Every reply is exactly the 10 bytes Resolve requests.
            (3, 0x06) => match s.stage {
                // Stage 0: hand Resolve our challenge to solve.
                AuthStage::Unauthenticated => {
                    let mut v = vec![0x06, 0x00];
                    v.extend_from_slice(&s.pc_challenge.to_le_bytes());
                    ControlReply::Data(v)
                }
                // Stage 2: our answer to Resolve's challenge.
                AuthStage::SendAnswer => {
                    let mut v = vec![0x06, 0x02];
                    v.extend_from_slice(&s.kbd_answer.to_le_bytes());
                    ControlReply::Data(v)
                }
                // Stage 4: success — 0x0258 = 600s re-auth interval,
                // then zeros (real capture, hid_sequence.md).
                AuthStage::Authenticated => {
                    ControlReply::Data(vec![0x06, 0x04, 0x58, 0x02, 0, 0, 0, 0, 0, 0])
                }
            },
            // Feature 0x08: serial number read (wLength 0x21 = 33):
            // `08` followed by the 32 ASCII serial bytes, exactly like
            // the real device (settings.py STR_SERIAL).
            (3, 0x08) => {
                let mut v = Vec::with_capacity(1 + SERIAL.len());
                v.push(0x08);
                v.extend_from_slice(SERIAL.as_bytes());
                ControlReply::Data(v)
            }
            // Input 0x04: key state snapshot
            (1, 0x04) => {
                let mut v = vec![0x04];
                for k in s.held.iter() {
                    v.extend_from_slice(&k.to_le_bytes());
                }
                ControlReply::Data(v)
            }
            // Input 0x07: battery snapshot (id + charging + level = 3,
            // matching the descriptor's two 1-byte inputs).
            (1, 0x07) => ControlReply::Data(vec![0x07, s.charging as u8, s.level]),
            _ => ControlReply::Stall,
        }
    }
}

/// Read the state for a DFU status/state report. dfuMANIFEST is
/// reported exactly once; the next report sees dfuIDLE, i.e. the
/// simulated "firmware validated, app restarted" outcome that the
/// updater's post-ZLP poll accepts as success.
fn take_dfu_state(s: &mut State) -> DfuState {
    let current = s.dfu_state;
    if current == DfuState::Manifest {
        s.dfu_state = DfuState::Idle;
    }
    current
}

/// 6-byte DFU status: bStatus OK, bwPollTimeout 0 (3 bytes LE),
/// bState, iString 0.
fn dfu_status_reply(state: DfuState) -> Vec<u8> {
    vec![0x00, 0x00, 0x00, 0x00, state as u8, 0x00]
}

/// Configuration descriptor mirroring the real hardware's composite
/// layout (86 bytes): IAD over if0+if1, a vendor-specific interface, a
/// DFU runtime interface, then the HID interface (number 2) with the
/// interrupt IN/OUT endpoints the reports actually travel over.
fn configuration_descriptor() -> [u8; 86] {
    let rdlen = REPORT_DESCRIPTOR.len() as u16;
    [
        0x09, 0x02, // bLength, bDescriptorType CONFIGURATION
        0x56, 0x00, // wTotalLength 86
        0x03, // bNumInterfaces
        0x01, // bConfigurationValue
        0x00, // iConfiguration
        0x80, // bmAttributes: bus powered
        0x32, // bMaxPower 100mA
        // IAD spanning if0+if1 (vendor function)
        0x08, 0x0b, 0x00, 0x02, 0xff, 0x03, 0x00, 0x02,
        // Interface 0: vendor specific, 0 endpoints
        0x09, 0x04, 0x00, 0x00, 0x00, 0xff, 0x03, 0x00, 0x00,
        // Vendor-specific 10-byte blob seen on the real device
        0x0a, 0x21, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // Interface 1: DFU runtime (AppSpecific/DFU), 0 endpoints
        0x09, 0x04, 0x01, 0x00, 0x00, 0xfe, 0x01, 0x01, 0x00,
        // DFU functional descriptor
        0x09, 0x21, 0x01, 0xe8, 0x03, 0x00, 0x02, 0x01, 0x01,
        // Interface 2: HID, 2 endpoints
        0x09, 0x04, 0x02, 0x00, 0x02, 0x03, 0x00, 0x00, 0x00,
        // HID descriptor (bcdHID 1.10 like the real device)
        0x09, 0x21, 0x10, 0x01,
        0x00, // country
        0x01, // bNumDescriptors
        0x22, // report descriptor type
        (rdlen & 0xff) as u8, (rdlen >> 8) as u8,
        // Interrupt IN endpoint 0x81, 64B, 10ms like the real device
        0x07, 0x05, 0x81, 0x03, 0x40, 0x00, INTERRUPT_INTERVAL_MS,
        // Interrupt OUT endpoint 0x01, 64B, 10ms
        0x07, 0x05, 0x01, 0x03, 0x40, 0x00, 0x0a,
    ]
}

fn string_descriptor(index: u8) -> Option<Vec<u8>> {
    let text = match index {
        1 => "Blackmagic design",
        2 => "DaVinci Resolve Speed Editor",
        3 => SERIAL,
        _ => return None,
    };
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let mut v = Vec::with_capacity(2 + utf16.len() * 2);
    v.push((2 + utf16.len() * 2) as u8);
    v.push(0x03);
    for w in utf16 {
        v.extend_from_slice(&w.to_le_bytes());
    }
    Some(v)
}

/// Davinci's challenge-response transform, faithful port of
/// KipJM/blackmacro-lib pico/modules/auth.py (itself adapted from
/// smunaut/blackmagic-misc). Challenge and answer are the 64-bit
/// little-endian payloads carried inside feature report 6.
const AUTH_MASK: u64 = 0xa79a_63f5_85d3_7bf0;

/// auth.py rol8: rotate the u64 right by one byte (LSB -> MSB).
fn rol8(v: u64) -> u64 {
    v.rotate_right(8)
}

/// Solver core shared by both directions: n = challenge & 7 picks the
/// byte-rotation count, `selector` (0x78 PC / 0x96 keyboard) chooses
/// the EVEN or ODD key-table entry by bit n of the rotated value.
fn auth_solve(challenge: u64, selector: u64, even: &[u64; 8], odd: &[u64; 8]) -> u64 {
    let n = (challenge & 7) as u32;
    // auth.py rol8n: rotate right by n bytes.
    let mut v = challenge.rotate_right(8 * n);
    let k = if (v & 1) == ((selector >> n) & 1) {
        even[n as usize]
    } else {
        v ^= rol8(v);
        odd[n as usize]
    };
    v ^ (rol8(v) & AUTH_MASK) ^ k
}

/// The transform Resolve applies to our challenge — we verify the
/// host's 06 03 answer against `pc_solve_challenge(our_challenge)`.
fn pc_solve_challenge(challenge: u64) -> u64 {
    const AUTH_EVEN_TBL: [u64; 8] = [
        0x3ae1206f97c10bc8,
        0x2a9ab32bebf244c6,
        0x20a6f8b8df9adf0a,
        0xaf80ece52cfc1719,
        0xec2ee2f7414fd151,
        0xb055adfd73344a15,
        0xa63d2e3059001187,
        0x751bf623f42e0dde,
    ];
    const AUTH_ODD_TBL: [u64; 8] = [
        0x3e22b34f502e7fde,
        0x24656b981875ab1c,
        0xa17f3456df7bf8c3,
        0x6df72e1941aef698,
        0x72226f011e66ab94,
        0x3831a3c606296b42,
        0xfd7ff81881332c89,
        0x61a3f6474ff236c6,
    ];
    auth_solve(challenge, 0x78, &AUTH_EVEN_TBL, &AUTH_ODD_TBL)
}

/// The transform the keyboard applies to Resolve's challenge — the
/// answer we return in the 06 02 feature report.
fn kbd_solve_challenge(challenge: u64) -> u64 {
    const AUTH_EVEN_TBL: [u64; 8] = [
        0x006d82d2aba84359,
        0x8094f1e1139a3aa6,
        0x2d3929003020a05c,
        0xd48c2ddea1133a4f,
        0xd654c05c5fd009d6,
        0x4c6fb9a3fd2862e5,
        0x6fd43b58528cba05,
        0xdce7a14a8971b6de,
    ];
    const AUTH_ODD_TBL: [u64; 8] = [
        // Bit 0 of selector 0x96 is 0, so ODD is unreachable for n=0.
        0x0000000000000000,
        0x655ab52052b84a3d,
        0x3142691fe0314ad4,
        0xca2f80438fc1e35e,
        0x52cc143ed3fabbf4,
        0xeb4cef3adea60827,
        0x7bc4f7d3aaffdc1c,
        0x147d4e5953db2540,
    ];
    auth_solve(challenge, 0x96, &AUTH_EVEN_TBL, &AUTH_ODD_TBL)
}

/// One firmware-update plateau probe. The JSON key in the gates file
/// matches `json_key`; every probe is optional and an absent key keeps
/// the default behavior (fixed report or stall).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GateKey {
    /// `A1 00 00 00 00 00 .. ..`: GET_STATUS.
    GetStatus,
    /// `A1 01 00 01 00 00 .. ..`: raw input report 0.
    In0,
    /// `C0 08 00 00 00 00 .. ..`: vendor read.
    Vendor08,
    /// `A1 01 01 03 02 00 08 00`: feature report 1 init override.
    Feature1,
}

impl GateKey {
    /// Probe table for the stall-by-default requests: setup packet ->
    /// gates-file key. Pure so tests can check routing without
    /// touching the file system. Feature 1 shares the file and key
    /// namespace but is answered before `get_report`, since it has a
    /// fixed default response instead of a stall. DFU class requests
    /// on interface 1 are intentionally not gates: the device's DFU
    /// state machine answers them.
    fn from_setup(bm: u8, request: u8, value: u16, index: u16) -> Option<Self> {
        match (bm, request, value, index) {
            (0xA1, 0x00, 0x0000, 0x0000) => Some(Self::GetStatus),
            (0xA1, 0x01, 0x0100, 0x0000) => Some(Self::In0),
            (0xC0, 0x08, 0x0000, 0x0000) => Some(Self::Vendor08),
            _ => None,
        }
    }

    fn json_key(self) -> &'static str {
        match self {
            Self::GetStatus => "getstatus",
            Self::In0 => "in0",
            Self::Vendor08 => "vendor08",
            Self::Feature1 => "feature1",
        }
    }
}

/// One gates-file lookup.
enum GateLookup {
    /// No gates file configured, the configured path does not exist
    /// yet, or the file has no key for this probe: no override, the
    /// request keeps its default behavior.
    Absent,
    /// The file exists but is unreadable, not a JSON object, or the
    /// value is not a hex string: the request stalls so a broken
    /// experiment is visible instead of silently falling back.
    Failed,
    /// Decoded override bytes.
    Bytes(Vec<u8>),
}

/// Parse two hex digits per byte, tolerating spaces and colons. Odd
/// length or non-hex means "no usable override".
fn parse_hex(s: &str) -> Option<Vec<u8>> {
    let digits: Vec<u8> = s
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b':')
        .collect();
    if digits.len() % 2 != 0 {
        return None;
    }
    digits
        .chunks_exact(2)
        .map(|pair| {
            let hi = (pair[0] as char).to_digit(16)?;
            let lo = (pair[1] as char).to_digit(16)?;
            Some((hi << 4 | lo) as u8)
        })
        .collect()
}

/// Read the gates file for one probe. The file is re-read on every
/// request: the updater probes a few times per second, so a
/// `tmp/gates.json` edit takes effect without restarting the app.
fn gate_lookup(gates: Option<&Path>, key: GateKey) -> GateLookup {
    let Some(path) = gates else {
        return GateLookup::Absent;
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        // A path the user has not created yet is "no overrides", the
        // same as not configuring one. Other IO errors are failures.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return GateLookup::Absent,
        Err(_) => return GateLookup::Failed,
    };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else {
        return GateLookup::Failed;
    };
    let Some(obj) = doc.as_object() else {
        return GateLookup::Failed;
    };
    let Some(value) = obj.get(key.json_key()) else {
        return GateLookup::Absent;
    };
    let Some(hex) = value.as_str() else {
        return GateLookup::Failed;
    };
    match parse_hex(hex) {
        Some(bytes) => GateLookup::Bytes(bytes),
        None => GateLookup::Failed,
    }
}

/// Probe reply for the gate requests, clamping to the host's wLength
/// here as well as in the server so the device side is safe on its
/// own. Only an explicit override answers; everything else keeps the
/// old stall.
fn gate_reply(gates: Option<&Path>, key: GateKey, length: u16) -> ControlReply {
    match gate_lookup(gates, key) {
        GateLookup::Bytes(mut bytes) => {
            bytes.truncate(length as usize);
            ControlReply::Data(bytes)
        }
        GateLookup::Absent | GateLookup::Failed => ControlReply::Stall,
    }
}

/// Feature report 1 reply: the gates file may override the captured
/// init response while the updater behavior is being mapped. An absent
/// key, no file or a not-yet-created path keeps the fixed response; a
/// file that exists but cannot be parsed stalls the probe.
fn feature1_reply(gates: Option<&Path>, length: u16) -> ControlReply {
    match gate_lookup(gates, GateKey::Feature1) {
        GateLookup::Bytes(mut bytes) => {
            bytes.truncate(length as usize);
            ControlReply::Data(bytes)
        }
        GateLookup::Absent => ControlReply::Data(INIT_FEATURE_RESPONSE.to_vec()),
        GateLookup::Failed => ControlReply::Stall,
    }
}

/// Reply enum for `control()`.
pub enum ControlReply {
    Data(Vec<u8>),
    Stall,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Drive the device through a full Resolve-style auth dance up to
    /// SendAnswer; returns our 10-byte challenge report (`06 00 <le8>`).
    fn drive_to_send_answer(dev: &SpeedEditor, pc_challenge: u64) -> Vec<u8> {
        dev.attach();
        // Resolve kicks auth: SET feature 6 stage 0 resets us.
        let ControlReply::Data(_) = dev.set_report(
            3,
            0x06,
            &[0x06, 0x00, 0, 0, 0, 0, 0, 0, 0, 0],
        ) else {
            panic!()
        };
        // GET feature 6 -> our challenge for the PC.
        let ControlReply::Data(chal_report) = dev.get_report(3, 0x06) else {
            panic!()
        };
        assert_eq!(chal_report.len(), 10);
        assert_eq!(chal_report[0], 0x06);
        assert_eq!(chal_report[1], 0x00);
        // Resolve sends its challenge: SET feature 6 stage 1.
        let mut msg = vec![0x06, 0x01];
        msg.extend_from_slice(&pc_challenge.to_le_bytes());
        let ControlReply::Data(_) = dev.set_report(3, 0x06, &msg) else {
            panic!()
        };
        chal_report
    }

    /// Parse a `:`-separated 10-byte hex field to u64 LE (e.g.
    /// "06:00:a5:98:91:4c:81:44:00:4d" -> bytes[2..10] as u64).
    fn csv_u64(field: &str) -> u64 {
        let bytes: Vec<u8> = field
            .split(':')
            .map(|h| u8::from_str_radix(h, 16).expect("hex byte"))
            .collect();
        assert_eq!(bytes.len(), 10, "bad csv field {field}");
        u64::from_le_bytes(bytes[2..10].try_into().unwrap())
    }

    #[test]
    fn handshake_state_machine() {
        let dev = SpeedEditor::new();
        // Drive with a fixed challenge pair from
        // correct_handshakes.csv row 1 (M0/M3 are our challenge side,
        // M1/M2 the PC's challenge and our answer).
        dev.set_pinned_challenge(0x4d0044814c9198a5);
        let chal_report = drive_to_send_answer(&dev, 0x318b45ab4cdd3131);
        assert_eq!(
            chal_report,
            vec![0x06, 0x00, 0xa5, 0x98, 0x91, 0x4c, 0x81, 0x44, 0x00, 0x4d]
        );
        // GET feature 6 -> our 10-byte answer report.
        let ControlReply::Data(ans) = dev.get_report(3, 0x06) else {
            panic!()
        };
        assert_eq!(
            ans,
            vec![0x06, 0x02, 0x47, 0xaf, 0x55, 0xbd, 0x25, 0x5b, 0xb5, 0x90]
        );
        // Resolve answers our challenge: SET feature 6 stage 3 -> auth.
        let mut msg = vec![0x06, 0x03];
        msg.extend_from_slice(&0xf97c3f1a3ad04e46u64.to_le_bytes());
        let ControlReply::Data(_) = dev.set_report(3, 0x06, &msg) else {
            panic!()
        };
        assert!(dev.authenticated());
        // Post-auth GET returns the 06 04 58 02 success trailer.
        let ControlReply::Data(v) = dev.get_report(3, 0x06) else {
            panic!()
        };
        assert_eq!(v, vec![0x06, 0x04, 0x58, 0x02, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn host_answer_verification() {
        // Stage 3 is order-checked but answer-lenient: the reference
        // itself notes the host check "doesn't actually impact if the
        // device functions", and Resolve 21's solver differs from the
        // captured-era tables (verified live: our pc_solve no longer
        // reproduces Resolve's answers).
        let dev = SpeedEditor::new();
        let chal = drive_to_send_answer(&dev, 0x1111222233334444);
        assert_eq!(chal[1], 0x00); // started from stage 0
        // In-order stage 3 with an arbitrary answer authenticates.
        let mut msg = vec![0x06, 0x03];
        msg.extend_from_slice(&pc_solve_challenge(0).to_le_bytes());
        assert!(matches!(dev.set_report(3, 0x06, &msg), ControlReply::Data(_)));
        assert!(dev.authenticated());
        let ControlReply::Data(v) = dev.get_report(3, 0x06) else {
            panic!()
        };
        assert_eq!(&v[..4], &[0x06, 0x04, 0x58, 0x02]);
        // Stage 3 out of order (fresh device) still resets and stalls.
        let dev2 = SpeedEditor::new();
        let mut bad = vec![0x06, 0x03];
        bad.extend_from_slice(&[0u8; 8]);
        assert!(matches!(dev2.set_report(3, 0x06, &bad), ControlReply::Stall));
        assert!(!dev2.authenticated());
    }

    /// Full fidelity check against the reference captures:
    /// samples/blackmacro-lib/notebooks/correct_handshakes.csv rows
    /// are real Resolve<->device exchanges. For every row,
    /// kbd_solve_challenge(M1) == M2 (we solve Resolve's challenge)
    /// and pc_solve_challenge(M0) == M3 (what Resolve must answer to
    /// ours, and what we verify in stage 3).
    #[test]
    fn auth_vectors_match_reference() {
        let csv = include_str!("../../../samples/blackmacro-lib/notebooks/correct_handshakes.csv");
        let mut rows = 0usize;
        for (i, line) in csv.lines().enumerate().skip(1) {
            if line.is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split(',').collect();
            assert_eq!(fields.len(), 5, "row {i}: {line}");
            assert!(fields[0].starts_with("06:00:"), "row {i}: {line}");
            assert!(fields[1].starts_with("06:01:"), "row {i}: {line}");
            assert!(fields[2].starts_with("06:02:"), "row {i}: {line}");
            assert!(fields[3].starts_with("06:03:"), "row {i}: {line}");
            assert_eq!(fields[4], "06:04:58:02:00:00:00:00:00:00", "row {i}");
            assert_eq!(
                kbd_solve_challenge(csv_u64(fields[1])),
                csv_u64(fields[2]),
                "row {i}: kbd solve"
            );
            assert_eq!(
                pc_solve_challenge(csv_u64(fields[0])),
                csv_u64(fields[3]),
                "row {i}: pc solve"
            );
            rows += 1;
        }
        assert_eq!(rows, 2611);
    }

    #[test]
    fn key_report_and_release() {
        let dev = SpeedEditor::new();
        dev.attach();
        dev.queue_key(SpeedEditorKey::StopPlay as u16, true);
        let r = dev.take_input_report().expect("key report");
        assert_eq!(r[0], 0x04);
        assert_eq!(r[1..3], [0x3c, 0x00]);
        dev.queue_key(SpeedEditorKey::StopPlay as u16, false);
        let r = dev.take_input_report().expect("release report");
        assert_eq!(r[1..3], [0x00, 0x00]);
    }

    #[test]
    fn taps_preserve_press_and_release_without_intermediate_polls() {
        let dev = SpeedEditor::new();
        dev.attach();
        let key = SpeedEditorKey::StopPlay as u16;
        dev.tap_key(key);
        dev.tap_key(key);

        for expected in [key, 0, key, 0] {
            let mut report = [0; 13];
            report[0] = 0x04;
            report[1..3].copy_from_slice(&expected.to_le_bytes());
            assert_eq!(dev.take_input_report().as_deref(), Some(report.as_slice()));
        }
        assert!(dev.take_input_report().is_none());
    }

    #[test]
    fn panel_led_reports_use_separate_masks() {
        let dev = SpeedEditor::new();
        dev.attach();

        let key_leds = u64::from_le_bytes([0x21, 0x09, 0x02, 0x02, 0x02, 0, 5, 0]);
        let jog_leds = u64::from_le_bytes([0x21, 0x09, 0x04, 0x02, 0x02, 0, 2, 0]);
        assert!(matches!(dev.control(key_leds, &[0x02, 0x20, 0, 0, 0x80]), ControlReply::Data(v) if v.is_empty()));
        assert!(matches!(dev.control(jog_leds, &[0x04, 0x01]), ControlReply::Data(v) if v.is_empty()));
        let state = dev.snapshot();
        assert_eq!(state.leds, 0x8000_0020);
        assert_eq!(state.jog_leds, 0x01);

        assert!(dev.control_output(&[0x02, 0x10, 0, 0, 0x40]));
        assert!(dev.control_output(&[0x04, 0x04]));
        assert!(!dev.control_output(&[0x07, 0xff]));
        let state = dev.snapshot();
        assert_eq!(state.leds, 0x4000_0010);
        assert_eq!(state.jog_leds, 0x04);
    }

    /// Decode a report-3 payload: (report id, mode, value, flag).
    fn decode_jog(r: &[u8]) -> (u8, u8, i32, u8) {
        assert_eq!(r.len(), 7);
        (
            r[0],
            r[1],
            i32::from_le_bytes(r[2..6].try_into().unwrap()),
            r[6],
        )
    }

    #[test]
    fn jog_relative_report() {
        let dev = SpeedEditor::new();
        dev.attach();
        dev.set_clock_ms(0);
        // Driven (slow) detents: 23 counts each, delta lands on the
        // next poll like the real wheel.
        dev.queue_jog(1);
        dev.queue_jog(1);
        let r = dev.take_input_report().expect("jog report");
        let (rid, mode, val, flag) = decode_jog(&r);
        assert_eq!((rid, mode, flag), (0x03, RELATIVE, 0xff));
        assert_eq!(val, 2 * JOG_COUNTS_PER_DETENT as i32);
        // Wheel at rest: no further reports.
        assert!(dev.take_input_report().is_none());
    }

    /// Driven regime: slow cadence never winds up the flywheel.
    #[test]
    fn jog_creep_is_driven() {
        let dev = SpeedEditor::new();
        dev.attach();
        dev.set_clock_ms(0);
        // 150ms cadence = 6.7 detents/s, under FLICK_ONSET_RATE = 8:
        // a deliberate scrub stays purely driven. (100ms is 10/s and
        // would now cross into flick coupling.)
        let mut now = 0u64;
        for _ in 0..30 {
            dev.queue_jog(1);
            now += 150;
            dev.set_clock_ms(now);
        }
        assert_eq!(dev.take_input_report().unwrap()[2..6], (30 * 23i32).to_le_bytes());
        // No inertia: even long after the last detent, nothing to say.
        dev.advance_clock_ms(5_000);
        assert!(dev.take_input_report().is_none());
    }

    /// Flick: a sustained fast run spins the flywheel up to the real
    /// wheel's band, coasts on inertia, and decays to a stop.
    #[test]
    fn jog_flick_spins_up_and_coasts() {
        let dev = SpeedEditor::new();
        dev.attach();
        dev.set_clock_ms(0);
        // 200ms at a 10ms detent cadence = 100 detents/s, then let go.
        for i in 0..20u64 {
            dev.set_clock_ms(i * 10);
            dev.queue_jog(1);
        }
        // Keep polling after the coast should have ended to catch a long tail.
        let mut deltas = Vec::new();
        for t in (200..=3_400u64).step_by(8) {
            dev.set_clock_ms(t);
            if let Some(r) = dev.take_input_report() {
                deltas.push(decode_jog(&r).2);
            }
        }
        // Deltas are hundreds of counts per 8ms poll (tens of
        // thousands counts/s — real flick territory, not the old
        // 256-count ceiling).
        let peak = *deltas.iter().max().unwrap();
        assert!(peak >= 160, "peak delta {peak} too small: {deltas:?}");
        // Integer quantization can bump a delta by +1 between adjacent
        // polls; over an 8-poll window the decay is strict while the
        // wheel still moves ≥8 counts per poll. The sub-count tail is
        // a sparse stream of 1s that also decays to nothing.
        let head_end = deltas.iter().position(|&d| d < 8).unwrap_or(deltas.len());
        assert!(deltas[..head_end].windows(9).all(|w| w[8] <= w[0]), "{deltas:?}");
        assert!(deltas[head_end..].iter().all(|&d| d <= 8));
        assert!(deltas.iter().all(|&d| d >= 0));
        // The reported stream is exactly the integer encoder's output:
        // its sum equals the parked shaft position.
        let total: i64 = deltas.iter().map(|&d| d as i64).sum();
        assert!(total > 8192, "flick total {total} < one turn");
        assert_eq!(dev.wheel_pos() as i64, total);
        assert!(deltas.len() <= 250, "coast lasted more than 2 seconds");
        assert!(dev.take_input_report().is_none());
    }

    /// Detents coalesced onto one millisecond (BLE batching can
    /// deliver a backlog in a single pass) keep a flick wound: the
    /// window estimate still sees the burst as a fast run, so the
    /// wheel keeps coupling momentum instead of collapsing to bare
    /// driven steps.
    #[test]
    fn jog_same_ms_burst_keeps_flick_alive() {
        // Control: 4 fast detents at 10ms (100/s, coupling 0.5 at
        // most — deliberately below OMEGA_MAX so the burst still has
        // headroom to add momentum), then coast to a stop.
        let spin_up = |dev: &SpeedEditor| {
            dev.set_clock_ms(0);
            for i in 0..4u64 {
                dev.set_clock_ms(i * 10);
                dev.queue_jog(1);
            }
        };
        let drain = |dev: &SpeedEditor| -> i64 {
            let mut t = 100u64;
            let mut sum = 0i64;
            loop {
                dev.set_clock_ms(t);
                match dev.take_input_report() {
                    Some(r) => sum += decode_jog(&r).2 as i64,
                    None => return sum,
                }
                t += 8;
                assert!(t < 20_000, "wheel never parked");
            }
        };
        let a = SpeedEditor::new();
        a.attach();
        spin_up(&a);
        let control = drain(&a);

        let b = SpeedEditor::new();
        b.attach();
        spin_up(&b);
        // 10 more detents, all landing on the same millisecond.
        b.set_clock_ms(100);
        for _ in 0..10 {
            b.queue_jog(1);
        }
        let burst = drain(&b);

        // Far more travel than 10 driven detents (230 counts) would
        // add: the burst must have kept coupling momentum.
        assert!(
            burst - control > 1_500,
            "coalesced burst added only {} counts over control",
            burst - control
        );
    }

    /// BLE-coalesced fast turn: batches of 3 detents arrive on one
    /// millisecond every 30ms (effective ~100 detents/s). The windowed
    /// rate estimate must see through the burst shape, ignite the
    /// flick, and leave the wheel coasting on inertia afterwards.
    #[test]
    fn jog_ble_plateau_burst_spins_up() {
        let dev = SpeedEditor::new();
        dev.attach();
        dev.set_clock_ms(0);
        for b in 0..8u64 {
            dev.set_clock_ms(b * 30);
            for _ in 0..3 {
                dev.queue_jog(1);
            }
        }
        // Host polls at 8ms for the next few seconds.
        let mut deltas = Vec::new();
        for t in (210..=3_000u64).step_by(8) {
            dev.set_clock_ms(t);
            if let Some(r) = dev.take_input_report() {
                deltas.push(decode_jog(&r).2);
            }
        }
        let total: i64 = deltas.iter().map(|&d| d as i64).sum();
        // 24 driven detents would move only 552 counts and then stop;
        // a wound-up flywheel keeps reporting for ~1s.
        assert!(total > 4_096, "burst barely coasted: {total} ({deltas:?})");
        assert!(deltas.iter().all(|&d| d >= 0));
        // Wheel eventually parks, like the unbatched flick.
        assert_eq!(dev.wheel_pos() as i64, total);
        assert!(dev.take_input_report().is_none());
    }

    /// A steady 60ms cadence — 16.7 detents/s, the fast edge of the
    /// measured D100H BLE plateau (arrival intervals 60-130ms, i.e.
    /// ~8-17 detents/s with jitter) — clears FLICK_ONSET_RATE = 8 and
    /// couples momentum: the wheel keeps reporting after the detents
    /// stop.
    #[test]
    fn jog_plateau_cadence_couples() {
        let dev = SpeedEditor::new();
        dev.attach();
        dev.set_clock_ms(0);
        for i in 0..20u64 {
            dev.set_clock_ms(i * 60);
            dev.queue_jog(1);
        }
        // Drain post-flick reports at the 8ms host cadence.
        let mut coast = 0i64;
        let mut t = 19 * 60;
        loop {
            dev.set_clock_ms(t);
            match dev.take_input_report() {
                Some(r) => coast += decode_jog(&r).2 as i64,
                None => break,
            }
            t += 8;
            assert!(t < 20_000, "wheel never parked");
        }
        // ω_ss = 54.6·16.7² ≈ 15k counts/s ≈ 1.8 rev/s ⇒ the coast
        // alone must exceed a few hundred driven counts by a wide margin.
        assert!(coast > 20 * 23 + 500, "no inertia after plateau: {coast}");
    }

    /// Report stream a flick produces on the wire: `cargo test -p
    /// dial-usbip flick_report_dump -- --ignored --nocapture`.
    /// 20 detents at 10ms spacing (a ~200ms flick), host polls at 8ms.
    #[test]
    #[ignore]
    fn flick_report_dump() {
        let dev = SpeedEditor::new();
        dev.attach();
        dev.set_clock_ms(0);
        for i in 0..20u64 {
            dev.set_clock_ms(i * 10);
            dev.queue_jog(1);
        }
        for t in (200..=3_400u64).step_by(8) {
            dev.set_clock_ms(t);
            if let Some(r) = dev.take_input_report() {
                let (rid, mode, v, flag) = decode_jog(&r);
                println!("t={t:>4}ms  rid={rid:#04x} mode={mode} delta={v:>5} flag={flag}");
            }
        }
    }

    /// A reverse run brakes the flywheel through zero and spins up the
    /// other way; at rest a reverse detent starts clean — no drift.
    #[test]
    fn jog_reversal_brakes_and_stops() {
        let dev = SpeedEditor::new();
        dev.attach();
        dev.set_clock_ms(0);
        for i in 0..15u64 {
            dev.set_clock_ms(i * 10);
            dev.queue_jog(1);
        }
        // One poll at t=150 collects the whole forward delta.
        dev.set_clock_ms(150);
        let pos_sum =
            decode_jog(&dev.take_input_report().expect("forward report")).2 as i64;
        // Sustained counter-flick: ω is driven through zero and the
        // wheel spins up backwards.
        for i in 0..30u64 {
            dev.set_clock_ms(150 + i * 10);
            dev.queue_jog(-1);
        }
        // Poll at an 8ms host cadence until the wheel parks: every
        // delta after the counter-flick is non-positive.
        let mut neg_sum: i64 = 0;
        for t in (448..=3_000u64).step_by(8) {
            dev.set_clock_ms(t);
            let Some(r) = dev.take_input_report() else { break };
            let v = decode_jog(&r).2;
            assert!(v <= 0, "positive delta {v} after reversal");
            neg_sum += v as i64;
        }
        assert!(neg_sum < -4096, "reversal barely moved: {neg_sum}");
        // Rest again: no drift.
        dev.advance_clock_ms(2_000);
        assert!(dev.take_input_report().is_none());
        // Stopped position = sum of everything reported.
        assert_eq!(dev.wheel_pos() as i64, pos_sum + neg_sum);
    }

    /// A detent arriving long after the wheel stopped is a fresh,
    /// purely-driven step (no inherited velocity, no stale dt).
    #[test]
    fn jog_gap_is_fresh_impulse() {
        let dev = SpeedEditor::new();
        dev.attach();
        dev.set_clock_ms(0);
        for i in 0..10u64 {
            dev.set_clock_ms(i * 10);
            dev.queue_jog(1);
        }
        // Poll at an 8ms cadence until the flywheel parks.
        let mut t = 100u64;
        loop {
            dev.set_clock_ms(t);
            if dev.take_input_report().is_none() {
                break;
            }
            t += 8;
            assert!(t < 10_000, "flywheel never stopped");
        }
        // >500ms gap: next detent is a fresh driven step.
        dev.set_clock_ms(t + 1_000);
        dev.queue_jog(1);
        let r = dev.take_input_report().expect("detent report");
        assert_eq!(decode_jog(&r).2, JOG_COUNTS_PER_DETENT as i32);
        dev.advance_clock_ms(2_000);
        assert!(dev.take_input_report().is_none());
    }

    /// Report stream the BLE-coalesced burst produces on the wire:
    /// `cargo test -p dial-usbip burst_report_dump -- --ignored
    /// --nocapture`. Batches of 3 same-ms detents every 30ms.
    #[test]
    #[ignore]
    fn burst_report_dump() {
        let dev = SpeedEditor::new();
        dev.attach();
        dev.set_clock_ms(0);
        for b in 0..8u64 {
            dev.set_clock_ms(b * 30);
            for _ in 0..3 {
                dev.queue_jog(1);
            }
        }
        for t in (210..=3_400u64).step_by(8) {
            dev.set_clock_ms(t);
            if let Some(r) = dev.take_input_report() {
                let (rid, mode, v, flag) = decode_jog(&r);
                println!("t={t:>4}ms  rid={rid:#04x} mode={mode} delta={v:>5} flag={flag}");
            }
        }
    }

    /// Absolute modes report the raw (unclamped) shaft; mode switches
    /// reset the angle like jog.py set_output_report.
    #[test]
    fn jog_absolute_modes() {
        let dev = SpeedEditor::new();
        dev.attach();
        dev.set_clock_ms(0);
        // Switch to ABSOLUTE_DEADZERO and step past the dead band.
        dev.control_output(&[0x03, 3]);
        let _ = dev.take_input_report(); // mode-change report
        // Driven cadence (6.7 detents/s, under FLICK_ONSET_RATE):
        // 150ms spacing keeps the shaft exact.
        for i in 0..15u64 {
            dev.set_clock_ms(i * 150);
            dev.queue_jog(1);
        }
        let r = dev.take_input_report().expect("abs report");
        assert_eq!(decode_jog(&r).2, 15 * JOG_ABS_COUNTS_PER_DETENT as i32);
        // Back inside the dead band reports 0, and switching to
        // RELATIVE wraps the angle into ±4096 (jog.py).
        dev.set_jog_mode(&mut dev.inner.state.lock().unwrap(), 0);
        assert!(dev.wheel_pos().abs() <= JOG_ABS_MAX as f64);
    }

    #[test]
    fn mode_two_keeps_native_jog_gain_separate_from_scroll() {
        let dev = SpeedEditor::new();
        dev.attach();
        dev.set_clock_ms(0);
        dev.control_output(&[0x03, 2]);
        let _ = dev.take_input_report(); // mode-change report

        for (led, expected) in [(0x01, 20_500), (0x04, 341)] {
            assert!(dev.control_output(&[0x04, led]));
            for direction in [1, -1] {
                dev.advance_clock_ms(650);
                dev.queue_jog(direction);
                let report = dev.take_input_report().expect("mode-2 report");
                assert_eq!(decode_jog(&report), (0x03, 2, direction * expected, 0xff));
            }
        }
    }

    /// Feature report 1 is the captured init reply (not the serial)
    /// and feature report 8 is `08` + the 32 ASCII serial bytes; both
    /// match the real-device captures (hid_sequence.md, settings.py).
    #[test]
    fn feature_reports_match_capture() {
        let dev = SpeedEditor::new();
        let ControlReply::Data(v1) = dev.get_report(3, 0x01) else {
            panic!("feature 1");
        };
        assert_eq!(v1, INIT_FEATURE_RESPONSE.to_vec());
        assert_eq!(v1, vec![0x01, 0x4D, 0x02, 0x25, 0x7B, 0x01, 0x05, 0x02]);

        let ControlReply::Data(v8) = dev.get_report(3, 0x08) else {
            panic!("feature 8");
        };
        assert_eq!(v8.len(), 0x21);
        assert_eq!(v8[0], 0x08);
        assert_eq!(&v8[1..], SERIAL.as_bytes());
    }

    /// Gates file fixture: a unique JSON file under the OS temp dir,
    /// rewritten in place to exercise the per-request re-read and
    /// removed on drop. (`tempfile` is not a dependency; tests only.)
    struct GatesFixture {
        path: PathBuf,
    }

    impl GatesFixture {
        fn new(contents: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!("dial-usbip-gates-{}-{n}.json", std::process::id());
            // The OS temp dir can deny the freshly built test exe (e.g.
            // Windows controlled-folder access); the workspace `target/`
            // dir the build itself writes is always usable.
            let temp = std::env::temp_dir().join(&name);
            let path = if std::fs::write(&temp, contents).is_ok() {
                temp
            } else {
                let dir = std::env::var_os("CARGO_MANIFEST_DIR")
                    .and_then(|m| {
                        let manifest = std::path::Path::new(&m);
                        manifest
                            .parent()
                            .and_then(|crates| crates.parent())
                            .map(|root| root.join("target"))
                    })
                    .unwrap_or_else(|| PathBuf::from("target"));
                let p = dir.join(name);
                std::fs::write(&p, contents).expect("write gates fixture");
                p
            };
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn rewrite(&self, contents: &str) {
            std::fs::write(&self.path, contents).expect("rewrite gates fixture");
        }
    }

    impl Drop for GatesFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// HID class GET_REPORT setup: bm 0xA1, request 0x01, wValue =
    /// report type/id, wIndex = interface 2, wLength.
    fn get_report_setup(report_type: u8, report_id: u8, length: u16) -> u64 {
        0xA1u64
            | (0x01u64 << 8)
            | (((report_type as u64) << 8 | report_id as u64) << 16)
            | (0x0002u64 << 32)
            | ((length as u64) << 48)
    }

    /// HID class SET_REPORT setup: bm 0x21, request 0x09, wValue =
    /// report type/id, wIndex = interface 2, wLength.
    fn set_report_setup(report_type: u8, report_id: u8, length: u16) -> u64 {
        0x21u64
            | (0x09u64 << 8)
            | (((report_type as u64) << 8 | report_id as u64) << 16)
            | (0x0002u64 << 32)
            | ((length as u64) << 48)
    }

    /// Control-IN setup for a class/vendor read.
    fn control_in_setup(bm: u8, request: u8, value: u16, index: u16, length: u16) -> u64 {
        bm as u64
            | ((request as u64) << 8)
            | ((value as u64) << 16)
            | ((index as u64) << 32)
            | ((length as u64) << 48)
    }

    /// DFU class request setup on the runtime interface (wIndex 1).
    fn dfu_setup(bm: u8, request: u8, value: u16, length: u16) -> u64 {
        control_in_setup(bm, request, value, 0x0001, length)
    }

    /// One DFU GETSTATUS reply (6 bytes).
    fn dfu_getstatus(dev: &SpeedEditor) -> Vec<u8> {
        match dev.control(dfu_setup(0xA1, 0x03, 0, 6), &[]) {
            ControlReply::Data(v) => v,
            ControlReply::Stall => panic!("DFU GETSTATUS stalled"),
        }
    }

    /// Feature 1 override: the gates file is read immediately before
    /// the report, re-read per request and clamped to wLength. An
    /// absent key (or no file) keeps the fixed init response; a broken
    /// configured file stalls the probe.
    #[test]
    fn feature1_override_from_gates_file() {
        let setup = get_report_setup(3, 0x01, 8);
        // No file -> captured init response.
        let dev = SpeedEditor::with_gates(None);
        let ControlReply::Data(v) = dev.control(setup, &[]) else {
            panic!("fixed feature 1");
        };
        assert_eq!(v, INIT_FEATURE_RESPONSE.to_vec());

        // A file without the key -> still the fixed response.
        let fixture = GatesFixture::new(r#"{"getstatus":"00"}"#);
        let dev = SpeedEditor::with_gates(Some(fixture.path().to_path_buf()));
        let ControlReply::Data(v) = dev.control(setup, &[]) else {
            panic!("unset feature1 key");
        };
        assert_eq!(v, INIT_FEATURE_RESPONSE.to_vec());

        // Override, re-read on the next request without a restart.
        fixture.rewrite(r#"{"feature1":"de:ad be ef"}"#);
        let ControlReply::Data(v) = dev.control(setup, &[]) else {
            panic!("feature1 override");
        };
        assert_eq!(v, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        fixture.rewrite(r#"{"feature1":"11 22 33 44 55 66 77 88 99"}"#);
        let ControlReply::Data(v) = dev.control(setup, &[]) else {
            panic!("feature1 override, clamped");
        };
        assert_eq!(v, vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);

        // A configured file that cannot be parsed stalls the probe.
        fixture.rewrite("{not json");
        assert!(matches!(dev.control(setup, &[]), ControlReply::Stall));
    }

    /// GET_STATUS / IN0 / vendor 0x08 probes answer from the gates
    /// file, clamped to wLength and re-read per request. Hex parsing
    /// tolerates separators; similar-looking setups stay unmapped.
    #[test]
    fn gates_file_drives_status_in0_vendor08() {
        assert_eq!(
            GateKey::from_setup(0xA1, 0x00, 0x0000, 0x0000),
            Some(GateKey::GetStatus)
        );
        assert_eq!(
            GateKey::from_setup(0xA1, 0x01, 0x0100, 0x0000),
            Some(GateKey::In0)
        );
        assert_eq!(
            GateKey::from_setup(0xC0, 0x08, 0x0000, 0x0000),
            Some(GateKey::Vendor08)
        );
        assert_eq!(GateKey::from_setup(0xA1, 0x01, 0x0306, 0x0000), None);
        assert_eq!(GateKey::from_setup(0x40, 0x08, 0x0000, 0x0000), None);
        assert_eq!(parse_hex("de:ad be ef"), Some(vec![0xDE, 0xAD, 0xBE, 0xEF]));
        assert_eq!(parse_hex("0"), None);
        assert_eq!(parse_hex("zz"), None);

        let fixture = GatesFixture::new(
            r#"{"getstatus":"de:ad be ef","in0":"01 02 03","vendor08":"c0 ff ee dd"}"#,
        );
        let dev = SpeedEditor::with_gates(Some(fixture.path().to_path_buf()));

        let status = control_in_setup(0xA1, 0x00, 0x0000, 0x0000, 2);
        let ControlReply::Data(v) = dev.control(status, &[]) else {
            panic!("GET_STATUS gate");
        };
        assert_eq!(v, vec![0xDE, 0xAD]); // clamped to wLength

        let in0 = control_in_setup(0xA1, 0x01, 0x0100, 0x0000, 64);
        let ControlReply::Data(v) = dev.control(in0, &[]) else {
            panic!("IN0 gate");
        };
        assert_eq!(v, vec![0x01, 0x02, 0x03]);

        let vendor = control_in_setup(0xC0, 0x08, 0x0000, 0x0000, 64);
        let ControlReply::Data(v) = dev.control(vendor, &[]) else {
            panic!("VENDOR08 gate");
        };
        assert_eq!(v, vec![0xC0, 0xFF, 0xEE, 0xDD]);

        // Per-request re-read: a rewritten file is live immediately.
        fixture.rewrite(r#"{"in0":"aa"}"#);
        let ControlReply::Data(v) = dev.control(in0, &[]) else {
            panic!("IN0 gate after rewrite");
        };
        assert_eq!(v, vec![0xAA]);
        // A key removed from the file goes back to a stall.
        assert!(matches!(dev.control(vendor, &[]), ControlReply::Stall));
    }

    /// GETSTATUS on interface 1 answers the DFU idle status:
    /// bStatus=OK, bwPollTimeout=0, bState=dfuIDLE(2), iString=0.
    /// (The updater reads bState at status byte offset 4.)
    #[test]
    fn dfu_getstatus_reports_idle() {
        let dev = SpeedEditor::new();
        assert_eq!(
            dfu_getstatus(&dev),
            vec![0x00, 0x00, 0x00, 0x00, 0x02, 0x00]
        );
        // GETSTATE agrees and returns the bare state byte.
        let ControlReply::Data(state) = dev.control(dfu_setup(0xA1, 0x05, 0, 1), &[]) else {
            panic!("DFU GETSTATE");
        };
        assert_eq!(state, vec![0x02]);
    }

    /// The updater's whole pre-flight + payload sequence, op for op:
    /// FUN_18004C410 reads GETSTATUS twice and requires bState 2;
    /// FUN_18004C6C0 checks 2, streams DNLOAD blocks (GETSTATUS after
    /// each must be 5), then ends with a ZLP and polls until bState 2.
    #[test]
    fn dfu_updater_download_flow() {
        let dev = SpeedEditor::new();
        // Pre-flight + download entry: dfuIdle, bStatus OK.
        assert_eq!(dfu_getstatus(&dev)[4], 2);
        assert_eq!(dfu_getstatus(&dev)[4], 2);
        for block in 0u16..3 {
            let setup = dfu_setup(0x21, 0x01, block, 0x0200);
            let reply = dev.control(setup, &[0x5a; 0x0200]);
            assert!(matches!(reply, ControlReply::Data(v) if v.is_empty()));
            // The chunk loop polls status and requires dfuDNLOAD-IDLE.
            assert_eq!(dfu_getstatus(&dev), vec![0x00, 0x00, 0x00, 0x00, 0x05, 0x00]);
            assert_eq!(dev.dfu_next_block(), block + 1);
        }
        // The ZLP ends the payload: manifest is observed once, then the
        // state reads back as dfuIdle, which the updater treats as the
        // successful end of the download.
        let zlp = dfu_setup(0x21, 0x01, 3, 0);
        assert!(matches!(dev.control(zlp, &[]), ControlReply::Data(v) if v.is_empty()));
        assert_eq!(dfu_getstatus(&dev)[4], 7);
        assert_eq!(
            dfu_getstatus(&dev),
            vec![0x00, 0x00, 0x00, 0x00, 0x02, 0x00]
        );
        assert_eq!(dev.dfu_next_block(), 3);
    }

    /// CLRSTATUS, ABORT and DETACH all return to dfuIdle and drop the
    /// block bookkeeping so a retry starts at block 0.
    #[test]
    fn dfu_clear_abort_detach_return_to_idle() {
        for &(request, value) in &[(0x04u8, 0u16), (0x06, 0), (0x00, 0x03e8)] {
            let dev = SpeedEditor::new();
            let setup = dfu_setup(0x21, 0x01, 9, 4);
            assert!(matches!(
                dev.control(setup, &[1, 2, 3, 4]),
                ControlReply::Data(_)
            ));
            assert_eq!(dfu_getstatus(&dev)[4], 5);
            assert_eq!(dev.dfu_next_block(), 10);
            let setup = dfu_setup(0x21, request, value, 0);
            assert!(
                matches!(dev.control(setup, &[]), ControlReply::Data(v) if v.is_empty()),
                "request {request:#04x}"
            );
            assert_eq!(dfu_getstatus(&dev)[4], 2, "request {request:#04x}");
            assert_eq!(dev.dfu_next_block(), 0, "request {request:#04x}");
        }
    }

    /// DFU lives strictly on wIndex 1: the HID feature-6 auth dance
    /// (wIndex 2) and the fixed feature-1 init report keep their
    /// routing before, during and after DFU traffic.
    #[test]
    fn dfu_routing_leaves_hid_and_auth_intact() {
        let dev = SpeedEditor::new();
        dev.attach();
        // The old getidle probe shape is DFU_GETSTATUS now, not a gate.
        assert_eq!(GateKey::from_setup(0xA1, 0x03, 0x0000, 0x0001), None);

        // SET feature 6 stage 0 through the control path (wIndex 2).
        let reset = set_report_setup(3, 0x06, 10);
        assert!(matches!(
            dev.control(reset, &[0x06, 0x00, 0, 0, 0, 0, 0, 0, 0, 0]),
            ControlReply::Data(_)
        ));
        let ControlReply::Data(chal) = dev.control(get_report_setup(3, 0x06, 10), &[]) else {
            panic!("feature 6 challenge");
        };
        assert_eq!(chal.len(), 10);
        assert_eq!(&chal[..2], &[0x06, 0x00]);

        // DFU traffic in the middle of the handshake does not disturb it.
        assert_eq!(dfu_getstatus(&dev)[4], 2);

        // SET feature 6 stage 1 (Resolve's challenge), GET our answer.
        let challenge = 0x1234_5678_9abc_def0u64;
        let mut msg = vec![0x06, 0x01];
        msg.extend_from_slice(&challenge.to_le_bytes());
        assert!(matches!(
            dev.control(set_report_setup(3, 0x06, 10), &msg),
            ControlReply::Data(_)
        ));
        let ControlReply::Data(ans) = dev.control(get_report_setup(3, 0x06, 10), &[]) else {
            panic!("feature 6 answer");
        };
        assert_eq!(&ans[..2], &[0x06, 0x02]);
        assert_eq!(&ans[2..], &kbd_solve_challenge(challenge).to_le_bytes());

        // Stage 3 completes authentication.
        let mut done = vec![0x06, 0x03];
        done.extend_from_slice(&[0u8; 8]);
        assert!(matches!(
            dev.control(set_report_setup(3, 0x06, 10), &done),
            ControlReply::Data(_)
        ));
        assert!(dev.authenticated());

        // Feature 1 still returns the captured init bytes.
        let ControlReply::Data(init) = dev.control(get_report_setup(3, 0x01, 8), &[]) else {
            panic!("feature 1");
        };
        assert_eq!(init, INIT_FEATURE_RESPONSE.to_vec());

        // A HID GET_PROTOCOL on wIndex 2 is not captured by DFU.
        assert!(matches!(
            dev.control(control_in_setup(0xA1, 0x03, 0x0000, 0x0002, 1), &[]),
            ControlReply::Stall
        ));
    }

    /// The retired `getidle` gate cannot override or shadow DFU
    /// GETSTATUS any more: interface 1 is answered by the state
    /// machine even with a gates file that still carries the old key.
    #[test]
    fn dfu_getstatus_retires_getidle_gate() {
        let fixture = GatesFixture::new(r#"{"getidle":"01 02 03 04 05 06 07"}"#);
        let dev = SpeedEditor::with_gates(Some(fixture.path().to_path_buf()));
        assert_eq!(
            dfu_getstatus(&dev),
            vec![0x00, 0x00, 0x00, 0x00, 0x02, 0x00]
        );
    }

    /// No gates file, a path that does not exist yet, a missing key,
    /// malformed hex, invalid JSON and non-string/non-object documents
    /// keep the probes stalled (the old behavior). Feature 1 still
    /// answers its fixed response when there is no usable file; only
    /// a file that exists but cannot be parsed stalls it.
    #[test]
    fn gates_file_absent_or_broken_stalls_probes() {
        let status = control_in_setup(0xA1, 0x00, 0x0000, 0x0000, 2);
        let dev = SpeedEditor::with_gates(None);
        assert!(matches!(dev.control(status, &[]), ControlReply::Stall));

        // Configured but not created yet: same as no file for the
        // fixed report, still a stall for the updater probes.
        static MISSING: AtomicU64 = AtomicU64::new(0);
        let missing = std::env::temp_dir().join(format!(
            "dial-usbip-missing-{}-{}.json",
            std::process::id(),
            MISSING.fetch_add(1, Ordering::Relaxed)
        ));
        let dev = SpeedEditor::with_gates(Some(missing));
        assert!(matches!(dev.control(status, &[]), ControlReply::Stall));
        let ControlReply::Data(v) = dev.control(get_report_setup(3, 0x01, 8), &[]) else {
            panic!("fixed feature 1 with a not-yet-created gates file");
        };
        assert_eq!(v, INIT_FEATURE_RESPONSE.to_vec());

        let fixture = GatesFixture::new("{}");
        let dev = SpeedEditor::with_gates(Some(fixture.path().to_path_buf()));
        assert!(matches!(dev.control(status, &[]), ControlReply::Stall));
        let ControlReply::Data(v) = dev.control(get_report_setup(3, 0x01, 8), &[]) else {
            panic!("fixed feature 1 with empty gates file");
        };
        assert_eq!(v, INIT_FEATURE_RESPONSE.to_vec());

        // Malformed hex, non-string values, non-object JSON and
        // invalid JSON all fail the request rather than falling back.
        for broken in [
            r#"{"getstatus":"0"}"#,
            r#"{"getstatus":0}"#,
            "[]",
            "{not json",
        ] {
            fixture.rewrite(broken);
            assert!(
                matches!(dev.control(status, &[]), ControlReply::Stall),
                "broken gates file {broken}"
            );
        }
        // Feature 1 is stalled by a broken file as well, rather than
        // silently answering the captured bytes.
        fixture.rewrite("{not json");
        assert!(matches!(
            dev.control(get_report_setup(3, 0x01, 8), &[]),
            ControlReply::Stall
        ));
    }

    /// Installed HID reports keep priority over the gates file:
    /// feature 6 auth traffic is never diverted (even when the file is
    /// broken), and similar-looking setups stay unmapped.
    #[test]
    fn installed_hid_reports_keep_priority_over_gates_file() {
        let fixture = GatesFixture::new("{not json");
        let dev = SpeedEditor::with_gates(Some(fixture.path().to_path_buf()));
        // GET feature 6 -> real auth challenge reply, file not consulted.
        let setup = get_report_setup(3, 0x06, 10);
        let ControlReply::Data(v) = dev.control(setup, &[]) else {
            panic!("feature 6 reply");
        };
        assert_eq!(v[0], 0x06);
        assert_eq!(v.len(), 10);
        let unknown = control_in_setup(0xA1, 0x02, 0x0000, 0x0000, 64);
        assert!(matches!(dev.control(unknown, &[]), ControlReply::Stall));
    }
}
