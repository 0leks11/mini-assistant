use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{debug, error, info};

use super::aec::{AecConfig, AecProcessor, SharedAecTelemetry};

/// Channel selection mode for the 8-channel PDM microphone array
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChannelMode {
    /// Use only primary microphone (channel 0)
    #[allow(dead_code)]
    Ch0,
    /// Delay-and-sum beamformer: average of 4 physical mics (channels 0..3)
    /// Attenuates incoherent ambient noise by 6 dB
    #[default]
    Avg4,
    /// Custom channel index (0..7)
    #[allow(dead_code)]
    Ch(usize),
}

/// Decimator and downmixer: converts 8-channel S32_LE @ 48kHz to 1-channel S16_LE @ 16kHz (3:1 integer decimation).
/// Uses a 3-tap FIR anti-aliasing filter to prevent aliasing distortion above 8kHz.
pub struct Decimator {
    channel_mode: ChannelMode,
    bit_shift: u32,
    gain: f32,
    raw_buffer: Vec<u8>,
    pub out_chunk_buffer: Vec<u8>,
    ref_chunk_buffer: Vec<i16>,
    aec: Option<AecProcessor>,
}

impl Decimator {
    /// Create new Decimator with specified channel mode, bit shift (default 16 for PDM), and gain.
    pub fn new(channel_mode: ChannelMode, bit_shift: u32, gain: f32) -> Self {
        Self {
            channel_mode,
            bit_shift,
            gain,
            raw_buffer: Vec::with_capacity(4096),
            out_chunk_buffer: Vec::with_capacity(512),
            ref_chunk_buffer: Vec::with_capacity(256),
            aec: None,
        }
    }

    /// Enable Acoustic Echo Cancellation (MDF AEC) on the capture stream
    pub fn with_aec(mut self, aec_config: AecConfig) -> Self {
        if aec_config.enabled {
            self.aec = Some(AecProcessor::new(aec_config));
        } else {
            self.aec = None;
        }
        self
    }

    /// Enable MDF AEC wired with lock-free runtime telemetry and live enable toggle.
    pub fn with_aec_and_telemetry(
        mut self,
        aec_config: AecConfig,
        telemetry: Option<Arc<SharedAecTelemetry>>,
    ) -> Self {
        match telemetry {
            Some(telem) => {
                self.aec = Some(AecProcessor::new(aec_config).with_shared_telemetry(telem));
            }
            None => return self.with_aec(aec_config),
        }
        self
    }

    /// Return current AEC metrics when echo cancellation is active.
    #[allow(dead_code)]
    pub fn aec_metrics(&self) -> Option<super::aec::AecMetrics> {
        self.aec.as_ref().map(AecProcessor::get_metrics)
    }

    /// Default configuration for Station Mini 1 (YNDX-0004) PDM array:
    /// 4-mic beamforming average, 16-bit right shift from S32_LE, 1.0x gain.
    #[allow(dead_code)]
    pub fn default_mini() -> Self {
        Self::new(ChannelMode::Avg4, 16, 1.0)
    }

    /// Extract single sample from 8-channel S32_LE frame (32 bytes = 8 x 4 bytes)
    #[inline]
    fn extract_frame_sample(&self, frame_bytes: &[u8]) -> i32 {
        let (ch_pairs, _) = frame_bytes.as_chunks::<4>();
        match self.channel_mode {
            ChannelMode::Ch0 => {
                if !ch_pairs.is_empty() {
                    i32::from_le_bytes(ch_pairs[0])
                } else {
                    0
                }
            }
            ChannelMode::Avg4 => {
                let count = ch_pairs.len().min(4);
                if count > 0 {
                    let sum: i64 = ch_pairs[..count]
                        .iter()
                        .map(|b| i32::from_le_bytes(*b) as i64)
                        .sum();
                    (sum / count as i64) as i32
                } else {
                    0
                }
            }
            ChannelMode::Ch(idx) => {
                if idx < ch_pairs.len() {
                    i32::from_le_bytes(ch_pairs[idx])
                } else {
                    0
                }
            }
        }
    }

    /// Extract single reference sample from channel 6 (hardware loopback of DAC / amplifier)
    #[inline]
    fn extract_ref_sample(frame_bytes: &[u8]) -> i32 {
        let (ch_pairs, _) = frame_bytes.as_chunks::<4>();
        if ch_pairs.len() > 6 {
            i32::from_le_bytes(ch_pairs[6])
        } else {
            0
        }
    }

    /// Process incoming raw bytes from ALSA capture stream (8ch S32_LE 48kHz).
    /// Returns 16ms chunks of 1-channel S16_LE 16kHz PCM (512 bytes = 256 samples).
    pub fn process(&mut self, incoming: &[u8]) -> Vec<Vec<u8>> {
        self.raw_buffer.extend_from_slice(incoming);

        let mut ready_chunks = Vec::new();
        // 3 frames @ 48kHz (3 * 32 bytes = 96 bytes) produce 1 output sample @ 16kHz
        const BYTES_PER_48K_FRAME: usize = 32; // 8 channels * 4 bytes
        const BYTES_PER_DECIMATION_BLOCK: usize = BYTES_PER_48K_FRAME * 3; // 96 bytes
        const TARGET_CHUNK_BYTES: usize = 512; // 256 samples * 2 bytes = 16ms @ 16kHz

        let block_count = self.raw_buffer.len() / BYTES_PER_DECIMATION_BLOCK;
        if block_count == 0 {
            return ready_chunks;
        }

        for i in 0..block_count {
            let offset = i * BYTES_PER_DECIMATION_BLOCK;
            let f0 = &self.raw_buffer[offset..offset + BYTES_PER_48K_FRAME];
            let f1 =
                &self.raw_buffer[offset + BYTES_PER_48K_FRAME..offset + 2 * BYTES_PER_48K_FRAME];
            let f2 = &self.raw_buffer
                [offset + 2 * BYTES_PER_48K_FRAME..offset + 3 * BYTES_PER_48K_FRAME];

            let s0 = self.extract_frame_sample(f0) as i64;
            let s1 = self.extract_frame_sample(f1) as i64;
            let s2 = self.extract_frame_sample(f2) as i64;

            // 3-tap FIR anti-aliasing triangular low-pass filter: y = (s0 + 2*s1 + s2) / 4
            let filtered = (s0 + 2 * s1 + s2) / 4;

            // Scale and bit shift from 32-bit PDM to 16-bit PCM
            let shifted = filtered >> self.bit_shift;
            let with_gain = (shifted as f32) * self.gain;
            let clamped = with_gain.clamp(-32768.0, 32767.0) as i16;

            self.out_chunk_buffer
                .extend_from_slice(&clamped.to_le_bytes());

            if self.aec.is_some() {
                let r0 = Self::extract_ref_sample(f0) as i64;
                let r1 = Self::extract_ref_sample(f1) as i64;
                let r2 = Self::extract_ref_sample(f2) as i64;
                let ref_filtered = (r0 + 2 * r1 + r2) / 4;
                let ref_shifted = ref_filtered >> self.bit_shift;
                let ref_clamped = (ref_shifted as f32).clamp(-32768.0, 32767.0) as i16;
                self.ref_chunk_buffer.push(ref_clamped);
            }

            if self.out_chunk_buffer.len() >= TARGET_CHUNK_BYTES {
                ready_chunks.push(self.out_chunk_buffer.split_off(TARGET_CHUNK_BYTES));
                let last = ready_chunks.len() - 1;
                std::mem::swap(&mut ready_chunks[last], &mut self.out_chunk_buffer);

                if let Some(ref mut aec) = self.aec {
                    if self.ref_chunk_buffer.len() >= 256 {
                        if aec.is_enabled() || aec.has_shared_telemetry() {
                            let chunk = &mut ready_chunks[last];
                            let mut mic_pcm = [0i16; 256];
                            let (in_pairs, _) = chunk.as_chunks::<2>();
                            for (in_bytes, sample) in in_pairs.iter().zip(mic_pcm.iter_mut()) {
                                *sample = i16::from_le_bytes(*in_bytes);
                            }
                            let mut out_pcm = [0i16; 256];
                            aec.process_frame(
                                &mic_pcm,
                                &self.ref_chunk_buffer[..256],
                                &mut out_pcm,
                            );
                            if aec.is_enabled() {
                                let (out_pairs, _) = chunk.as_chunks_mut::<2>();
                                for (sample, out_bytes) in out_pcm.iter().zip(out_pairs.iter_mut())
                                {
                                    out_bytes.copy_from_slice(&sample.to_le_bytes());
                                }
                            }
                        }
                        self.ref_chunk_buffer.drain(..256);
                    }
                }
            }
        }

        let consumed = block_count * BYTES_PER_DECIMATION_BLOCK;
        self.raw_buffer.drain(..consumed);

        ready_chunks
    }
}

/// Configuration for direct ALSA microphone capture
#[derive(Debug, Clone)]
pub struct AlsaCaptureConfig {
    pub device: String,
    pub channel_mode: ChannelMode,
    pub bit_shift: u32,
    pub gain: f32,
    pub custom_arecord_path: Option<PathBuf>,
    pub aec: AecConfig,
    pub aec_telemetry: Option<Arc<SharedAecTelemetry>>,
}

impl Default for AlsaCaptureConfig {
    fn default() -> Self {
        Self {
            device: "hw:0,2".to_string(),
            channel_mode: ChannelMode::Avg4,
            bit_shift: 16,
            gain: 1.0,
            custom_arecord_path: None,
            aec: AecConfig::default(),
            aec_telemetry: None,
        }
    }
}

/// One process-local capture owner. Release only when both owned resources
/// are retired. An unresolved owner dropped during failure keeps the slot
/// closed for this process; it cannot falsely authorize a second capture.
struct CaptureLease {
    slot: Option<Arc<AtomicBool>>,
    retirement_required: bool,
}

impl CaptureLease {
    fn acquire(slot: Arc<AtomicBool>) -> Result<Self> {
        slot.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| anyhow::anyhow!("Previous capture owner is not proven retired"))?;
        Ok(Self {
            slot: Some(slot),
            retirement_required: false,
        })
    }

    fn require_retirement(&mut self) {
        self.retirement_required = true;
    }

    fn release(&mut self) {
        if let Some(slot) = self.slot.take() {
            slot.store(false, Ordering::SeqCst);
        }
    }
}

impl Drop for CaptureLease {
    fn drop(&mut self) {
        if !self.retirement_required {
            // Start failed before owning a child or reader.
            self.release();
        } else if self.slot.is_some() {
            error!("Unresolved capture ownership; further capture starts disabled in this process");
        }
    }
}

fn capture_owner_slot() -> Arc<AtomicBool> {
    static SLOT: std::sync::OnceLock<Arc<AtomicBool>> = std::sync::OnceLock::new();
    SLOT.get_or_init(|| Arc::new(AtomicBool::new(false)))
        .clone()
}

const CAPTURE_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Direct ALSA capture manager running `arecord` to capture raw PDM mic streams from `hw:0,2`
pub struct AlsaCapture {
    child: Option<Child>,
    reader: Option<std::thread::JoinHandle<()>>,
    is_running: Arc<AtomicBool>,
    lease: CaptureLease,
    stop_attempted: bool,
    reader_failed: bool,
}

impl AlsaCapture {
    /// Start capturing audio from hardware ALSA device, downmixing and decimating to 16kHz mono PCM.
    pub fn start(config: AlsaCaptureConfig, tx_mic: mpsc::Sender<Vec<u8>>) -> Result<Self> {
        // Must precede path selection/spawn; even a second start with another
        // config cannot race an unresolved old capture in this process.
        let lease = CaptureLease::acquire(capture_owner_slot())?;
        let arecord_bin = detect_arecord(config.custom_arecord_path.as_deref());

        #[cfg(test)]
        let arecord_bin = {
            if std::env::var("MINI_ARECORD_PATH").is_ok()
                || std::env::var("MINI_CAPTURE_SOURCE_PATH").is_ok()
            {
                arecord_bin
            } else {
                None
            }
        };

        let capture_path = match arecord_bin {
            Some(path) => path,
            None => {
                #[cfg(not(test))]
                anyhow::bail!("No capture executable available; microphone unavailable");
                #[cfg(test)]
                {
                    // Test-only synthetic raw input; use the same owned std
                    // reader thread instead of an async task that could not
                    // retire while sync stop ran on its executor thread.
                    struct SilentReader;
                    impl std::io::Read for SilentReader {
                        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                            buf.fill(0);
                            Ok(buf.len())
                        }
                    }
                    let mut capture = Self::new_owner(None, lease);
                    capture.attach_reader(SilentReader, config, tx_mic)?;
                    return Ok(capture);
                }
            }
        };

        let is_mini_pcm_source = capture_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.contains("mini_pcm_source"))
            .unwrap_or(false);

        info!(
            "Starting ALSA microphone capture via {} on device {} (8ch S32_LE 48kHz)...",
            capture_path.display(),
            config.device
        );

        let mut cmd = Command::new(&capture_path);
        if is_mini_pcm_source {
            cmd.args(["-D", &config.device]);
            cmd.env("LD_LIBRARY_PATH", "/system/vendor/quasar/libs");
        } else {
            cmd.args([
                "-D",
                &config.device,
                "-c",
                "8",
                "-r",
                "48000",
                "-f",
                "S32_LE",
                "-t",
                "raw",
                "-q",
            ]);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        let child = cmd.spawn().with_context(|| {
            format!(
                "Failed to spawn capture binary at {}",
                capture_path.display()
            )
        })?;
        // Own the child immediately: even a later stdout/thread-start
        // failure goes through the bounded retirement path.
        let mut capture = Self::new_owner(Some(child), lease);
        let stdout = capture
            .child
            .as_mut()
            .and_then(|child| child.stdout.take())
            .context("Failed to take capture stdout pipe")?;
        capture.attach_reader(stdout, config, tx_mic)?;
        Ok(capture)
    }

    fn new_owner(child: Option<Child>, mut lease: CaptureLease) -> Self {
        if child.is_some() {
            lease.require_retirement();
        }
        Self {
            child,
            reader: None,
            is_running: Arc::new(AtomicBool::new(true)),
            lease,
            stop_attempted: false,
            reader_failed: false,
        }
    }

    fn attach_reader(
        &mut self,
        reader: impl std::io::Read + Send + 'static,
        config: AlsaCaptureConfig,
        tx_mic: mpsc::Sender<Vec<u8>>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.reader.is_none() && !self.stop_attempted,
            "Capture reader already attached or retiring"
        );
        let worker_running = self.is_running.clone();
        let handle = std::thread::Builder::new()
            .name("mini-capture-reader".into())
            .spawn(move || {
                run_capture_reader(reader, config, tx_mic, worker_running);
            })
            .context("Failed to spawn capture reader")?;
        self.reader = Some(handle);
        self.lease.require_retirement();
        Ok(())
    }

    /// Check if capture is running (not proof of retirement).
    #[allow(dead_code)]
    pub fn is_running(&self) -> bool {
        self.is_running.load(Ordering::SeqCst)
    }

    /// Request stop and prove child+reader retirement before returning success.
    /// On timeout/error, unresolved handles stay owned; no new capture may start.
    pub fn stop(&mut self) -> Result<()> {
        self.stop_with_timeout(CAPTURE_STOP_TIMEOUT)
    }

    fn stop_with_timeout(&mut self, timeout: std::time::Duration) -> Result<()> {
        use std::time::{Duration, Instant};
        self.stop_attempted = true;
        self.is_running.store(false, Ordering::SeqCst);
        let deadline = Instant::now() + timeout;
        if let Some(child) = self.child.as_mut() {
            match child
                .try_wait()
                .context("Failed to inspect owned capture child")?
            {
                Some(_) => self.child = None,
                None => {
                    debug!("Stopping owned AlsaCapture child process...");
                    if let Err(e) = child.kill() {
                        // It may have exited concurrently; only try_wait
                        // confirmation permits clearing the owned handle.
                        debug!("Capture child kill request failed: {e}");
                    }
                }
            }
        }

        loop {
            if let Some(child) = self.child.as_mut() {
                if child
                    .try_wait()
                    .context("Failed to reap owned capture child")?
                    .is_some()
                {
                    self.child = None;
                }
            }
            if self
                .reader
                .as_ref()
                .is_some_and(std::thread::JoinHandle::is_finished)
            {
                // Never join a thread that may still be blocked in read or
                // queue admission. is_finished is thread retirement proof.
                if self.reader.take().unwrap().join().is_err() {
                    self.reader_failed = true;
                }
            }
            if self.child.is_none() && self.reader.is_none() {
                self.lease.release();
                anyhow::ensure!(
                    !self.reader_failed,
                    "Capture reader panicked but is retired"
                );
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            anyhow::ensure!(
                !remaining.is_zero(),
                "Capture retirement timed out (child_pending={}, reader_pending={})",
                self.child.is_some(),
                self.reader.is_some()
            );
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
        }
    }
}

impl Drop for AlsaCapture {
    fn drop(&mut self) {
        if self.child.is_none() && self.reader.is_none() {
            self.lease.release();
            return;
        }
        // A caller that already hit the deadline gets one non-blocking final
        // check, not a second wait. If still unresolved, dropping this owner
        // cannot release the process-local start slot. Global process exit
        // is distinct from proof of child reap/reader retirement.
        let timeout = if self.stop_attempted {
            std::time::Duration::ZERO
        } else {
            CAPTURE_STOP_TIMEOUT
        };
        if let Err(e) = self.stop_with_timeout(timeout) {
            error!("Capture owner dropped without clean retirement: {e}");
        }
    }
}

// The production stdout reader, callable with a synthetic in-memory stream.
fn run_capture_reader(
    mut reader: impl std::io::Read,
    config: AlsaCaptureConfig,
    tx_mic: mpsc::Sender<Vec<u8>>,
    is_running: Arc<AtomicBool>,
) {
    let telemetry = config.aec_telemetry.clone();
    if let Some(ref telemetry) = telemetry {
        telemetry.capture_started();
    }
    let mut decimator = Decimator::new(config.channel_mode, config.bit_shift, config.gain)
        .with_aec_and_telemetry(config.aec, config.aec_telemetry);
    let mut buf = [0u8; 16384];

    'capture: while is_running.load(Ordering::SeqCst) {
        match reader.read(&mut buf) {
            Ok(0) => {
                info!("AlsaCapture arecord stdout reached EOF");
                break;
            }
            Ok(n) => {
                if !is_running.load(Ordering::SeqCst) {
                    break;
                }
                let chunks = decimator.process(&buf[..n]);
                for mut chunk in chunks {
                    loop {
                        if !is_running.load(Ordering::SeqCst) {
                            break 'capture;
                        }
                        match tx_mic.try_send(chunk) {
                            Ok(()) => break,
                            Err(mpsc::error::TrySendError::Full(pending)) => {
                                // Preserve the exact pending frame while running,
                                // but do not block a stopped reader indefinitely
                                // on a consumer that may itself be retiring.
                                chunk = pending;
                                std::thread::sleep(std::time::Duration::from_millis(5));
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => break 'capture,
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                error!("AlsaCapture read error: {}", e);
                break;
            }
        }
    }
    if let Some(ref telemetry) = telemetry {
        telemetry.capture_ended();
    }
    is_running.store(false, Ordering::SeqCst);
}

fn detect_arecord(custom_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = custom_path {
        if p.exists() {
            return Some(p.to_path_buf());
        }
    }

    if let Ok(p) = std::env::var("MINI_CAPTURE_SOURCE_PATH") {
        let path = PathBuf::from(p);
        if path.exists() {
            return Some(path);
        }
    }

    if let Ok(p) = std::env::var("MINI_ARECORD_PATH") {
        let path = PathBuf::from(p);
        if path.exists() {
            return Some(path);
        }
    }

    let candidates = [
        "/data/opt/mini-assistant/mini_pcm_source",
        "./mini_pcm_source",
        "/system/workdir/bin/arecord",
        "/usr/bin/arecord",
    ];
    for cand in candidates {
        let p = Path::new(cand);
        if p.exists() {
            return Some(p.to_path_buf());
        }
    }

    if let Ok(path) = which_bin("mini_pcm_source") {
        return Some(path);
    }

    if let Ok(path) = which_bin("arecord") {
        return Some(path);
    }

    None
}

fn which_bin(name: &str) -> Result<PathBuf> {
    if let Ok(paths) = std::env::var("PATH") {
        for dir in paths.split(':') {
            let p = Path::new(dir).join(name);
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    anyhow::bail!("Binary '{}' not found in PATH", name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decimator_ratio_and_alignment() {
        let mut decimator = Decimator::new(ChannelMode::Ch0, 16, 1.0);
        // 96 bytes = 3 frames of 8-channel S32_LE (3 * 32 = 96)
        let mut block = vec![0u8; 96];
        // In frame 0, set channel 0 to 1000 << 16
        let val: i32 = 1000 << 16;
        block[0..4].copy_from_slice(&val.to_le_bytes());
        // In frame 1, set channel 0 to 2000 << 16
        let val1: i32 = 2000 << 16;
        block[32..36].copy_from_slice(&val1.to_le_bytes());
        // In frame 2, set channel 0 to 1000 << 16
        let val2: i32 = 1000 << 16;
        block[64..68].copy_from_slice(&val2.to_le_bytes());

        // Process should consume the 96 bytes and accumulate 1 sample (2 bytes)
        let chunks = decimator.process(&block);
        assert!(
            chunks.is_empty(),
            "Chunk requires 512 bytes before emitting"
        );
        assert_eq!(decimator.out_chunk_buffer.len(), 2);

        // Filter calculation: (1000 + 2*2000 + 1000) / 4 = 6000 / 4 = 1500
        let s = i16::from_le_bytes(decimator.out_chunk_buffer[0..2].try_into().unwrap());
        assert_eq!(s, 1500);
    }

    #[test]
    fn test_decimator_avg4_extraction() {
        let mut decimator = Decimator::new(ChannelMode::Avg4, 16, 1.0);
        let mut block = vec![0u8; 96];

        // Frame 0: ch0=100, ch1=200, ch2=300, ch3=400 (avg = 250)
        let ch0: i32 = 100 << 16;
        let ch1: i32 = 200 << 16;
        let ch2: i32 = 300 << 16;
        let ch3: i32 = 400 << 16;
        block[0..4].copy_from_slice(&ch0.to_le_bytes());
        block[4..8].copy_from_slice(&ch1.to_le_bytes());
        block[8..12].copy_from_slice(&ch2.to_le_bytes());
        block[12..16].copy_from_slice(&ch3.to_le_bytes());

        // Frame 1 and 2: same values so filter produces exact 250
        block[32..36].copy_from_slice(&ch0.to_le_bytes());
        block[36..40].copy_from_slice(&ch1.to_le_bytes());
        block[40..44].copy_from_slice(&ch2.to_le_bytes());
        block[44..48].copy_from_slice(&ch3.to_le_bytes());

        block[64..68].copy_from_slice(&ch0.to_le_bytes());
        block[68..72].copy_from_slice(&ch1.to_le_bytes());
        block[72..76].copy_from_slice(&ch2.to_le_bytes());
        block[76..80].copy_from_slice(&ch3.to_le_bytes());

        let _ = decimator.process(&block);
        assert_eq!(decimator.out_chunk_buffer.len(), 2);
        let s = i16::from_le_bytes(decimator.out_chunk_buffer[0..2].try_into().unwrap());
        assert_eq!(s, 250);
    }

    #[test]
    fn test_decimator_chunk_framing() {
        let mut decimator = Decimator::new(ChannelMode::Ch0, 16, 1.0);
        // Feed exactly 256 blocks of 96 bytes = 24,576 bytes
        // 256 output samples = 512 bytes = exactly 1 chunk
        let block = vec![0u8; 96 * 256];
        let chunks = decimator.process(&block);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 512);
        assert_eq!(decimator.out_chunk_buffer.len(), 0);
    }

    #[test]
    fn test_decimator_clamping() {
        let mut decimator = Decimator::new(ChannelMode::Ch0, 0, 1.0);
        let mut block = vec![0u8; 96];
        let loud: i32 = 100_000;
        block[0..4].copy_from_slice(&loud.to_le_bytes());
        block[32..36].copy_from_slice(&loud.to_le_bytes());
        block[64..68].copy_from_slice(&loud.to_le_bytes());

        let _ = decimator.process(&block);
        let s = i16::from_le_bytes(decimator.out_chunk_buffer[0..2].try_into().unwrap());
        assert_eq!(s, 32767);
    }

    #[test]
    fn test_decimator_aec_disabled_passthrough() {
        let aec_cfg = AecConfig {
            enabled: false,
            ..Default::default()
        };
        let mut decimator = Decimator::new(ChannelMode::Ch0, 16, 1.0).with_aec(aec_cfg);
        // Feed 256 blocks of 96 bytes
        let mut block = vec![0u8; 96 * 256];
        let val: i32 = 1234 << 16;
        for i in 0..256 {
            let offset = i * 96;
            block[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
            block[offset + 32..offset + 36].copy_from_slice(&val.to_le_bytes());
            block[offset + 64..offset + 68].copy_from_slice(&val.to_le_bytes());
        }
        let chunks = decimator.process(&block);
        assert_eq!(chunks.len(), 1);
        let sample = i16::from_le_bytes([chunks[0][0], chunks[0][1]]);
        assert_eq!(sample, 1234);
    }

    #[test]
    fn test_decimator_aec_reenable_does_not_resurrect_pre_bypass_reference() {
        // Actual 8ch interleaved capture conversion, not a mocked AEC result.
        // Repeat each 16kHz fixture sample across its three S32 48kHz frames,
        // so this test has deterministic downsampling and a Ch6 reference.
        fn block(mic: &[i16; 256], reference: &[i16; 256]) -> Vec<u8> {
            let mut raw = Vec::with_capacity(96 * 256);
            for (&m, &r) in mic.iter().zip(reference) {
                let mut frame = [0u8; 32];
                frame[0..4].copy_from_slice(&(i32::from(m) << 16).to_le_bytes());
                frame[24..28].copy_from_slice(&(i32::from(r) << 16).to_le_bytes());
                for _ in 0..3 {
                    raw.extend_from_slice(&frame);
                }
            }
            raw
        }

        let cfg = AecConfig {
            enabled: true,
            ..Default::default()
        };
        let telemetry = SharedAecTelemetry::new(cfg.clone());
        let mut decimator = Decimator::new(ChannelMode::Ch0, 16, 1.0)
            .with_aec_and_telemetry(cfg, Some(telemetry.clone()));
        let mut prng = 12345u32;
        let mut delayed = [0i16; 16];
        let mut index = 0;
        for _ in 0..80 {
            let mut reference = [0i16; 256];
            let mut mic = [0i16; 256];
            for (r, m) in reference.iter_mut().zip(&mut mic) {
                prng = prng.wrapping_mul(1664525).wrapping_add(1013904223);
                *r = ((prng >> 16) as i16) / 3;
                *m = delayed[index] / 2;
                delayed[index] = *r;
                index = (index + 1) % delayed.len();
            }
            assert_eq!(decimator.process(&block(&mic, &reference)).len(), 1);
        }
        let before = telemetry.snapshot();
        assert!(before.adapted_blocks > 25, "fixture must warm real MDF");
        assert!(
            before.ref_rms_dbfs > -50.0,
            "fixture must contain local reference"
        );

        // Runtime switch via the same shared enable handle used by Acoustic UI.
        // The bypass interval is longer than delay/filter history; no original
        // playback remains in either current microphone or reference.
        telemetry.set_enabled(false);
        let silence = [0i16; 256];
        let silent_block = block(&silence, &silence);
        for _ in 0..32 {
            assert_eq!(decimator.process(&silent_block), vec![vec![0; 512]]);
        }
        let bypass = telemetry.snapshot();
        assert_eq!(bypass.dtd_status, "DISABLED");
        assert_eq!(bypass.ref_rms_dbfs, -120.0);

        telemetry.set_enabled(true);
        // First actual new near-end signal, with a silent reference.
        let near = std::array::from_fn(|i| if i % 2 == 0 { 220i16 } else { -180i16 });
        let output = decimator.process(&block(&near, &silence));
        let expected: Vec<u8> = near.iter().flat_map(|s| s.to_le_bytes()).collect();
        let resumed = telemetry.snapshot();
        assert_eq!(
            resumed.ref_rms_dbfs, -120.0,
            "AEC resurrected pre-bypass reference into a silent capture block"
        );
        assert_eq!(resumed.dtd_status, "MUTED");
        assert_eq!(
            resumed.adapted_blocks, 0,
            "new AEC session must converge afresh"
        );
        assert_eq!(
            output,
            vec![expected],
            "current near-end PCM must be preserved"
        );

        // Actual new local reference must restart adaptation, not leave AEC
        // disabled merely to satisfy the silent-reference assertion.
        let reference = std::array::from_fn(|i| if i % 2 == 0 { 6000i16 } else { -5000i16 });
        let mic = std::array::from_fn(|i| reference[i] / 2);
        assert_eq!(decimator.process(&block(&mic, &reference)).len(), 1);
        let converging = telemetry.snapshot();
        assert_eq!(converging.dtd_status, "CONVERGING");
        assert_eq!(converging.adapted_blocks, 1);

        // A control toggle with no bypassed capture block is not an input
        // discontinuity. It is intentionally not observed by the processor.
        telemetry.set_enabled(false);
        telemetry.set_enabled(true);
        assert_eq!(decimator.process(&block(&mic, &reference)).len(), 1);
        assert_eq!(telemetry.snapshot().adapted_blocks, 2);
    }

    #[test]
    fn test_capture_eof_does_not_report_stale_reference_as_live() {
        let aec = AecConfig {
            enabled: true,
            ..Default::default()
        };
        let telemetry = SharedAecTelemetry::new(aec.clone());
        let config = AlsaCaptureConfig {
            channel_mode: ChannelMode::Ch0,
            aec,
            aec_telemetry: Some(telemetry.clone()),
            ..Default::default()
        };
        // One real synthetic 8ch capture block with non-silent Ch6.
        let mut frame = [0u8; 32];
        frame[0..4].copy_from_slice(&(3000i32 << 16).to_le_bytes());
        frame[24..28].copy_from_slice(&(6000i32 << 16).to_le_bytes());
        let raw = frame.repeat(3 * 256);
        let (tx, mut rx) = mpsc::channel(4);
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = running.clone();
        let first_config = config.clone();
        std::thread::spawn(move || {
            run_capture_reader(std::io::Cursor::new(raw), first_config, tx, worker_running);
        })
        .join()
        .unwrap();
        assert!(!running.load(Ordering::SeqCst));
        assert_eq!(rx.try_recv().unwrap().len(), 512);
        let snapshot = telemetry.snapshot();
        assert!(snapshot.enabled, "capture loss is not an owner AEC toggle");
        assert_eq!(snapshot.blocks_processed, 1);
        assert!(
            snapshot.ref_rms_dbfs > -70.0,
            "fixture must record a real non-silent reference"
        );
        assert_eq!(
            snapshot.dtd_status, "CAPTURE_UNAVAILABLE",
            "capture EOF must not display its last reference as active"
        );
        assert!(!snapshot.capture_available);

        // Reuse the same telemetry for a sequential fresh reader. Hold first
        // read and EOF independently to observe pending, live and terminal
        // states through the actual worker, not direct status injection.
        struct HeldReader {
            cursor: std::io::Cursor<Vec<u8>>,
            start: Option<std::sync::mpsc::Receiver<()>>,
            entered: std::sync::mpsc::Sender<()>,
            ending: std::sync::mpsc::Sender<()>,
            release: std::sync::mpsc::Receiver<()>,
        }
        impl std::io::Read for HeldReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                use std::time::Duration;
                if let Some(start) = self.start.take() {
                    self.entered.send(()).unwrap();
                    start.recv_timeout(Duration::from_secs(2)).unwrap();
                }
                let n = std::io::Read::read(&mut self.cursor, buf)?;
                if n == 0 {
                    self.ending.send(()).unwrap();
                    self.release.recv_timeout(Duration::from_secs(2)).unwrap();
                }
                Ok(n)
            }
        }
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let (start_tx, start_rx) = channel();
        let (entered_tx, entered_rx) = channel();
        let (ending_tx, ending_rx) = channel();
        let (release_tx, release_rx) = channel();
        let reader = HeldReader {
            cursor: std::io::Cursor::new(vec![0; 96 * 256]),
            start: Some(start_rx),
            entered: entered_tx,
            ending: ending_tx,
            release: release_rx,
        };
        let (tx, mut rx) = mpsc::channel(4);
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = running.clone();
        let worker = std::thread::spawn(move || {
            run_capture_reader(reader, config, tx, worker_running);
        });
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let pending = telemetry.snapshot();
        start_tx.send(()).unwrap();
        ending_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let fresh = telemetry.snapshot();
        let frame = rx.try_recv().unwrap();
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(pending.dtd_status, "IDLE");
        assert!(!pending.capture_available);
        assert_eq!(pending.blocks_processed, 1);
        assert_eq!(fresh.dtd_status, "MUTED");
        assert!(fresh.capture_available);
        assert_eq!(fresh.ref_rms_dbfs, -120.0);
        assert_eq!(fresh.blocks_processed, 2);
        assert_eq!(frame, vec![0; 512]);
        assert_eq!(telemetry.snapshot().dtd_status, "CAPTURE_UNAVAILABLE");
        assert!(!running.load(Ordering::SeqCst));
    }

    #[test]
    fn test_capture_reader_stop_releases_full_queue_without_consumer_drain() {
        use std::time::{Duration, Instant};

        // Two distinguishable synthetic capture blocks, no actual microphone.
        fn raw_block(value: i16) -> Vec<u8> {
            let mut frame = [0u8; 32];
            frame[..4].copy_from_slice(&(i32::from(value) << 16).to_le_bytes());
            frame.repeat(3 * 256)
        }
        let mut raw = raw_block(111);
        raw.extend(raw_block(222));

        // First prove ordinary bounded backpressure preserves both frames in
        // order while the reader is running, rather than dropping a full send.
        for stop_while_full in [false, true] {
            let aec = AecConfig {
                enabled: false,
                ..Default::default()
            };
            let telemetry = SharedAecTelemetry::new(aec.clone());
            let config = AlsaCaptureConfig {
                channel_mode: ChannelMode::Ch0,
                aec,
                aec_telemetry: Some(telemetry.clone()),
                ..Default::default()
            };
            let (tx, mut rx) = mpsc::channel(1);
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let running = Arc::new(AtomicBool::new(true));
            let worker_running = running.clone();
            let stream = std::io::Cursor::new(raw.clone());
            let worker = std::thread::spawn(move || {
                run_capture_reader(stream, config, tx, worker_running);
                let _ = done_tx.send(());
            });
            // Actual decimator has processed two frames. Capacity one and
            // consumer untouched means the second send is now backpressured.
            let deadline = Instant::now() + Duration::from_secs(2);
            while telemetry.snapshot().blocks_processed < 2 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            let reached_full = telemetry.snapshot().blocks_processed == 2;
            if stop_while_full {
                running.store(false, Ordering::SeqCst);
                let exited_without_drain = done_rx.recv_timeout(Duration::from_millis(500)).is_ok();
                // Always release the old reader on red before asserting.
                if exited_without_drain {
                    let first = rx.try_recv().unwrap();
                    assert_eq!(first, 111i16.to_le_bytes().repeat(256));
                    assert!(
                        rx.try_recv().is_err(),
                        "stopped reader sent the blocked tail"
                    );
                }
                drop(rx);
                worker.join().unwrap();
                assert!(reached_full, "fixture must reach real raw queue contention");
                assert!(
                    exited_without_drain,
                    "stopped capture reader stuck on full raw queue"
                );
                assert_eq!(telemetry.snapshot().dtd_status, "CAPTURE_UNAVAILABLE");
            } else {
                let first = rx.try_recv().unwrap();
                assert_eq!(first, 111i16.to_le_bytes().repeat(256));
                assert!(done_rx.recv_timeout(Duration::from_secs(1)).is_ok());
                let second = rx.try_recv().unwrap();
                assert_eq!(second, 222i16.to_le_bytes().repeat(256));
                worker.join().unwrap();
                assert!(reached_full);
            }
        }
    }

    #[test]
    fn test_capture_stop_waits_for_reader_retirement_before_success() {
        use std::sync::mpsc::channel;
        use std::time::{Duration, Instant};

        struct HeldReader {
            entered: std::sync::mpsc::Sender<()>,
            release: std::sync::mpsc::Receiver<()>,
            dropped: std::sync::mpsc::Sender<()>,
        }
        impl std::io::Read for HeldReader {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                self.entered.send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(2)).unwrap();
                Ok(0)
            }
        }
        impl Drop for HeldReader {
            fn drop(&mut self) {
                let _ = self.dropped.send(());
            }
        }

        let (entered_tx, entered_rx) = channel();
        let (release_tx, release_rx) = channel();
        let (dropped_tx, dropped_rx) = channel();
        let (tx, _rx) = mpsc::channel(1);
        let slot = Arc::new(AtomicBool::new(false));
        let mut capture =
            AlsaCapture::new_owner(None, CaptureLease::acquire(slot.clone()).unwrap());
        let running = capture.is_running.clone();
        capture
            .attach_reader(
                HeldReader {
                    entered: entered_tx,
                    release: release_rx,
                    dropped: dropped_tx,
                },
                AlsaCaptureConfig::default(),
                tx,
            )
            .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let returned = Arc::new(AtomicBool::new(false));
        let observed_return = returned.clone();
        let releaser = std::thread::spawn(move || {
            while running.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            // Simulate an ordinarily slow but eventually released read.
            // If old stop already returned, release immediately for cleanup.
            let deadline = Instant::now() + Duration::from_millis(100);
            while !observed_return.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            release_tx.send(()).unwrap();
        });
        capture.stop().unwrap();
        let retired_at_return = dropped_rx.try_recv().is_ok();
        returned.store(true, Ordering::SeqCst);
        releaser.join().unwrap();
        if !retired_at_return {
            dropped_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        }
        assert!(
            retired_at_return,
            "capture stop reported success before reader retired"
        );
        assert!(capture.reader.is_none());
        assert!(CaptureLease::acquire(slot).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn test_capture_stop_timeout_retains_reader_and_blocks_new_owner_until_join() {
        use std::sync::mpsc::channel;
        use std::time::{Duration, Instant};
        struct StuckReader {
            entered: std::sync::mpsc::Sender<()>,
            release: std::sync::mpsc::Receiver<()>,
            dropped: std::sync::mpsc::Sender<()>,
        }
        impl std::io::Read for StuckReader {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                self.entered.send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(2)).unwrap();
                Ok(0)
            }
        }
        impl Drop for StuckReader {
            fn drop(&mut self) {
                let _ = self.dropped.send(());
            }
        }
        for drop_unresolved in [false, true] {
            let (entered_tx, entered_rx) = channel();
            let (release_tx, release_rx) = channel();
            let (dropped_tx, dropped_rx) = channel();
            let (tx, _rx) = mpsc::channel(1);
            let slot = Arc::new(AtomicBool::new(false));
            let lease = CaptureLease::acquire(slot.clone()).unwrap();
            // In the retained-owner case, an actual bounded fake child can
            // already be killed/reaped while a synthetic reader remains held.
            let child = if drop_unresolved {
                None
            } else {
                Some(
                    Command::new("python3")
                        .args(["-c", "import time; time.sleep(3)"])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .unwrap(),
                )
            };
            let mut capture = AlsaCapture::new_owner(child, lease);
            capture
                .attach_reader(
                    StuckReader {
                        entered: entered_tx,
                        release: release_rx,
                        dropped: dropped_tx,
                    },
                    AlsaCaptureConfig::default(),
                    tx,
                )
                .unwrap();
            entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
            let began = Instant::now();
            let timeout = capture.stop_with_timeout(Duration::from_millis(100));
            let elapsed = began.elapsed();
            assert!(timeout.is_err());
            assert!(elapsed < Duration::from_millis(500));
            assert!(!capture.is_running(), "stop flag is not retirement proof");
            assert!(
                capture.child.is_none(),
                "fixture's owned fake child should be reaped"
            );
            assert!(
                capture.reader.is_some(),
                "unresolved reader must remain owned"
            );
            assert!(CaptureLease::acquire(slot.clone()).is_err());
            if drop_unresolved {
                // Explicit stop already timed out. Drop must not wait again
                // or free the slot merely because the caller releases it.
                let began = Instant::now();
                drop(capture);
                assert!(began.elapsed() < Duration::from_millis(500));
                assert!(CaptureLease::acquire(slot.clone()).is_err());
                release_tx.send(()).unwrap();
                dropped_rx.recv_timeout(Duration::from_secs(1)).unwrap();
                // No JoinHandle proof remains after owner drop. Even late
                // exit must not reopen a process-local poisoned slot.
                assert!(CaptureLease::acquire(slot).is_err());
            } else {
                release_tx.send(()).unwrap();
                capture.stop().unwrap();
                assert!(capture.reader.is_none());
                assert!(CaptureLease::acquire(slot).is_ok());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_capture_stop_reaps_owned_fake_child_and_joins_reader() {
        let slot = Arc::new(AtomicBool::new(false));
        let lease = CaptureLease::acquire(slot.clone()).unwrap();
        // Bounded synthetic helper with a real pipe, no microphone/audio.
        let mut child = Command::new("python3")
            .args(["-c", "import time; time.sleep(3)"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut capture = AlsaCapture::new_owner(Some(child), lease);
        let (tx, _rx) = mpsc::channel(1);
        capture
            .attach_reader(stdout, AlsaCaptureConfig::default(), tx)
            .unwrap();
        assert!(CaptureLease::acquire(slot.clone()).is_err());
        capture.stop().unwrap();
        assert!(capture.child.is_none());
        assert!(capture.reader.is_none());
        assert!(CaptureLease::acquire(slot).is_ok());
    }

    #[tokio::test]
    async fn test_alsa_capture_mock_lifecycle() {
        let (tx, mut rx) = mpsc::channel(10);
        let config = AlsaCaptureConfig::default();
        let mut capture = AlsaCapture::start(config, tx).unwrap();
        assert!(capture.is_running());

        // In mock mode without arecord binary, it emits silence chunks
        let first_chunk = tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv())
            .await
            .expect("Must receive chunk")
            .expect("Channel must not be empty");
        assert_eq!(first_chunk.len(), 512);

        let (other, _other_rx) = mpsc::channel(1);
        assert!(AlsaCapture::start(AlsaCaptureConfig::default(), other).is_err());
        capture.stop().unwrap();
        assert!(!capture.is_running());
        let (next, _next_rx) = mpsc::channel(1);
        let mut successor = AlsaCapture::start(AlsaCaptureConfig::default(), next).unwrap();
        successor.stop().unwrap();
    }
}
