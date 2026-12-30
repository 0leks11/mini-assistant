//! Partitioned Block Frequency Domain Adaptive Filter (MDF / PBFDAF).
//!
//! High-performance, low-latency acoustic echo canceller for embedded ARM Cortex-A53.
//! Uses overlap-save FFT block filtering partitioned into K sub-blocks of length N,
//! achieving long impulse response coverage (128ms) with low processing latency (16ms).

use num_complex::Complex32;
use rustfft::{Fft, FftPlanner};
use std::sync::Arc;

use super::res::{ResConfig, ResidualEchoSuppressor};

pub const BLOCK_SIZE: usize = 256; // N = 256 samples (16ms @ 16kHz)
pub const FFT_SIZE: usize = 512; // 2N = 512 points overlap-save FFT
pub const NUM_PARTITIONS: usize = 8; // K = 8 partitions (total length L = 2048 samples = 128ms)

#[derive(Debug, Clone)]
pub struct MdfConfig {
    pub step_size: f32,          // mu (adaptation rate, typically 0.15 .. 0.35)
    pub power_leak: f32,         // lambda (PSD smoothing factor, typically 0.90 .. 0.95)
    pub regularization: f32,     // epsilon (avoids division by zero in quiet bins)
    pub max_attenuation_db: f32, // clamp for residual suppression (e.g. 25.0 dB)
    pub res: ResConfig,
}

impl Default for MdfConfig {
    fn default() -> Self {
        Self {
            step_size: 0.75,
            power_leak: 0.92,
            regularization: 0.02,
            max_attenuation_db: 30.0,
            res: ResConfig::default(),
        }
    }
}

pub struct PartitionedMdfFilter {
    config: MdfConfig,
    fft: Arc<dyn Fft<f32>>,
    ifft: Arc<dyn Fft<f32>>,
    // History of reference signals in frequency domain: K partitions of size 2N
    x_freq: Vec<Vec<Complex32>>,
    // Adaptive filter weights in frequency domain: K partitions of size 2N
    w_freq: Vec<Vec<Complex32>>,
    // Reference signal time-domain history (last N samples for overlap-save)
    x_old: Vec<f32>,
    // Smoothed power spectral density per frequency bin
    power_spectrum: Vec<f32>,
    // Working buffers for FFT/IFFT (preallocated to guarantee zero runtime allocations)
    fft_in_out: Vec<Complex32>,
    d_hat_freq: Vec<Complex32>,
    e_freq: Vec<Complex32>,
    scratch: Vec<Complex32>,
    res: ResidualEchoSuppressor,
    // Real-time energy metrics
    energy_mic: f32,
    energy_ref: f32,
    energy_err: f32,
    coupling_gain_sq: f32,
    adapted_blocks: usize,
    dt_streak: usize,
    diverge_streak: usize,
    last_double_talk: bool,
    // Compact 32-band (0..8 kHz) & 6-band ERLE live telemetry (EMA smoothed, zero extra FFTs)
    band_before_pwr: [f32; 6],
    band_after_pwr: [f32; 6],
    spectrum_before_db: [f32; 32],
    spectrum_after_db: [f32; 32],
}

impl PartitionedMdfFilter {
    pub fn new(config: MdfConfig) -> Self {
        let mut planner = FftPlanner::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let ifft = planner.plan_fft_inverse(FFT_SIZE);

        let scratch_len = fft
            .get_inplace_scratch_len()
            .max(ifft.get_inplace_scratch_len());

        let res = ResidualEchoSuppressor::new(config.res.clone());

        Self {
            config,
            fft,
            ifft,
            x_freq: vec![vec![Complex32::default(); FFT_SIZE]; NUM_PARTITIONS],
            w_freq: vec![vec![Complex32::default(); FFT_SIZE]; NUM_PARTITIONS],
            x_old: vec![0.0; BLOCK_SIZE],
            power_spectrum: vec![1e-3; FFT_SIZE],
            fft_in_out: vec![Complex32::default(); FFT_SIZE],
            d_hat_freq: vec![Complex32::default(); FFT_SIZE],
            e_freq: vec![Complex32::default(); FFT_SIZE],
            scratch: vec![Complex32::default(); scratch_len],
            res,
            energy_mic: 0.0,
            energy_ref: 0.0,
            energy_err: 0.0,
            coupling_gain_sq: 1.0,
            adapted_blocks: 0,
            dt_streak: 0,
            diverge_streak: 0,
            last_double_talk: false,
            band_before_pwr: [1e-12; 6],
            band_after_pwr: [1e-12; 6],
            spectrum_before_db: [-120.0; 32],
            spectrum_after_db: [-120.0; 32],
        }
    }

    /// Start a fresh convergence epoch after the AEC path was bypassed.
    /// Prior weights, reference overlap/partitions, RES and smoothed metrics
    /// no longer describe the contiguous capture timeline. Reuse all buffers
    /// and FFT plans rather than allocating on the capture thread.
    pub fn reset(&mut self) {
        for partition in &mut self.x_freq {
            partition.fill(Complex32::default());
        }
        for partition in &mut self.w_freq {
            partition.fill(Complex32::default());
        }
        self.x_old.fill(0.0);
        self.power_spectrum.fill(1e-3);
        self.fft_in_out.fill(Complex32::default());
        self.d_hat_freq.fill(Complex32::default());
        self.e_freq.fill(Complex32::default());
        self.scratch.fill(Complex32::default());
        self.res.reset();
        self.energy_mic = 0.0;
        self.energy_ref = 0.0;
        self.energy_err = 0.0;
        self.coupling_gain_sq = 1.0;
        self.adapted_blocks = 0;
        self.dt_streak = 0;
        self.diverge_streak = 0;
        self.last_double_talk = false;
        self.band_before_pwr.fill(1e-12);
        self.band_after_pwr.fill(1e-12);
        self.spectrum_before_db.fill(-120.0);
        self.spectrum_after_db.fill(-120.0);
    }

    /// Processes one block of microphone input y(n) and aligned reference x(n) (BLOCK_SIZE = 256 samples).
    ///
    /// Returns the cleaned error block e(n) where the estimated acoustic echo and residual harmonics have been suppressed.
    pub fn process_block(
        &mut self,
        mic_block: &[f32],
        ref_block: &[f32],
        out_err_block: &mut [f32],
    ) {
        assert_eq!(mic_block.len(), BLOCK_SIZE);
        assert_eq!(ref_block.len(), BLOCK_SIZE);
        assert_eq!(out_err_block.len(), BLOCK_SIZE);

        // 1. Compute energies for telemetry and DTD
        let e_mic: f32 = mic_block.iter().map(|&s| s * s).sum();
        let e_ref: f32 = ref_block.iter().map(|&s| s * s).sum();
        self.energy_mic = 0.9 * self.energy_mic + 0.1 * e_mic;
        self.energy_ref = 0.9 * self.energy_ref + 0.1 * e_ref;

        // 2. Prepare reference 2N overlap block: [x_old (N), ref_block (N)]
        for (i, &sample) in ref_block.iter().enumerate().take(BLOCK_SIZE) {
            self.fft_in_out[i] = Complex32::new(self.x_old[i], 0.0);
            self.fft_in_out[BLOCK_SIZE + i] = Complex32::new(sample, 0.0);
            self.x_old[i] = sample;
        }

        // 3. FFT of reference block: X_0(m)
        self.fft
            .process_with_scratch(&mut self.fft_in_out, &mut self.scratch);

        // 4. Shift partition history in frequency domain: X_k = X_{k-1}
        for k in (1..NUM_PARTITIONS).rev() {
            let (left, right) = self.x_freq.split_at_mut(k);
            right[0].copy_from_slice(&left[k - 1]);
        }
        self.x_freq[0].copy_from_slice(&self.fft_in_out);

        // 5. Update power spectral density across all active partitions: P_total(f)
        // Fast attack (.max(total_pwr)) prevents cold-start/transient overshoot when PSD lags.
        let lambda = self.config.power_leak;
        let mut sum_total_pwr = 0.0f32;
        for i in 0..FFT_SIZE {
            let mut total_pwr = 0.0f32;
            for k in 0..NUM_PARTITIONS {
                total_pwr += self.x_freq[k][i].norm_sqr();
            }
            let ema = lambda * self.power_spectrum[i] + (1.0 - lambda) * total_pwr;
            self.power_spectrum[i] = ema.max(total_pwr);
            sum_total_pwr += self.power_spectrum[i];
        }
        let dynamic_reg = self
            .config
            .regularization
            .max(0.05 * (sum_total_pwr / FFT_SIZE as f32));

        // 6. Frequency-domain convolution: D_hat(f) = Sum_k W_k(f) * X_k(f)
        for i in 0..FFT_SIZE {
            self.fft_in_out[i] = Complex32::default();
        }
        for k in 0..NUM_PARTITIONS {
            let w_k = &self.w_freq[k];
            let x_k = &self.x_freq[k];
            for i in 0..FFT_SIZE {
                self.fft_in_out[i] += w_k[i] * x_k[i];
            }
        }
        // 7. IFFT to obtain time-domain estimated echo d_hat
        self.ifft
            .process_with_scratch(&mut self.fft_in_out, &mut self.scratch);
        let ifft_scale = 1.0 / FFT_SIZE as f32;

        // 8. Subtract estimated echo in time domain: e(n) = y(n) - d_hat[BLOCK_SIZE + n]
        // Overlap-save discards the first N samples; second N samples contain linear convolution result.
        let mut e_linear_energy = 0.0f32;
        let mut d_hat_energy = 0.0f32;
        for i in 0..BLOCK_SIZE {
            let d_hat = self.fft_in_out[BLOCK_SIZE + i].re * ifft_scale;
            self.d_hat_freq[i] = Complex32::default();
            self.d_hat_freq[BLOCK_SIZE + i] = Complex32::new(d_hat, 0.0);
            let err = mic_block[i] - d_hat;
            out_err_block[i] = err;
            e_linear_energy += err * err;
            d_hat_energy += d_hat * d_hat;
        }

        // Preserve bit-exact passthrough and avoid consuming warmup blocks when reference is silent.
        let has_ref = e_ref > 1e-6;
        if !has_ref && self.energy_ref <= 1e-6 && d_hat_energy <= 1e-12 {
            out_err_block.copy_from_slice(mic_block);
            self.diverge_streak = 0;
            self.dt_streak = 0;
            self.last_double_talk = false;
            self.energy_err = 0.9 * self.energy_err + 0.1 * e_mic;
            return;
        }

        // 8b. Anti-divergence guard: if subtraction amplifies energy well above raw mic,
        // clamp downstream audio back to raw mic immediately and reset diverging filter weights.
        let is_diverging =
            e_linear_energy > (e_mic * 2.0 + 2e-5) && d_hat_energy > (e_mic * 0.5 + 2e-5);
        let severe_divergence =
            e_linear_energy > (e_mic * 8.0 + 1e-4) && d_hat_energy > (e_mic * 2.0 + 1e-4);
        let mut reset_weights = false;
        if is_diverging {
            self.diverge_streak = self.diverge_streak.saturating_add(1);
            if severe_divergence || self.diverge_streak >= 4 {
                reset_weights = true;
            }
        } else {
            self.diverge_streak = 0;
        }

        // 9. Double-talk protection:
        // Compare near-end error (bounded by e_mic so diverged d_hat cannot lock DTD)
        // against coupling-scaled acoustic echo estimate and Geigel ratio.
        let is_warmup = self.adapted_blocks <= 25;
        let e_near = e_linear_energy.min(e_mic);
        let e_near_avg = self.energy_err.min(self.energy_mic);
        let expected_echo_inst = e_ref * self.coupling_gain_sq;
        let expected_echo_avg = self.energy_ref * self.coupling_gain_sq;
        let dt_acoustic = (e_near > (expected_echo_inst * 2.0 + 3e-4)
            && e_mic > (expected_echo_inst * 1.8 + 3e-4))
            || (e_near_avg > (expected_echo_avg * 2.0 + 4e-4)
                && self.energy_mic > (expected_echo_avg * 1.8 + 4e-4));
        let dt_geigel = (e_near > (e_ref.max(self.energy_ref) * 1.5 + 3e-4)
            || e_near_avg > (self.energy_ref * 1.5 + 4e-4))
            && (e_near > 3e-4 || e_near_avg > 5e-4);
        let raw_dt = has_ref && !is_warmup && (dt_acoustic || dt_geigel);
        let is_double_talk = if raw_dt {
            self.dt_streak = self.dt_streak.saturating_add(1);
            if self.dt_streak > 90 {
                // Guard against deadlock if speaker position/volume jumps significantly
                self.coupling_gain_sq = 1.0;
                self.dt_streak = 0;
                false
            } else {
                true
            }
        } else {
            self.dt_streak = 0;
            false
        };
        self.last_double_talk = is_double_talk;

        if has_ref
            && !is_double_talk
            && !is_diverging
            && e_ref > 1e-3
            && e_mic > 1e-5
            && e_linear_energy < e_mic * 0.35
        {
            let inst_gain_sq = (e_mic / e_ref).clamp(0.002, 2.0);
            self.coupling_gain_sq = 0.9 * self.coupling_gain_sq + 0.1 * inst_gain_sq;
        }

        if reset_weights {
            for w_k in &mut self.w_freq {
                w_k.fill(Complex32::default());
            }
            self.d_hat_freq.fill(Complex32::default());
            self.res.reset();
            self.diverge_streak = 0;
            self.dt_streak = 0;
            self.adapted_blocks = 0;
            self.coupling_gain_sq = 0.1;
            self.last_double_talk = false;
            out_err_block.copy_from_slice(mic_block);
            self.energy_err = 0.9 * self.energy_err + 0.1 * e_mic;
            for (i, &val) in mic_block.iter().enumerate().take(BLOCK_SIZE) {
                self.e_freq[i] = Complex32::default();
                self.e_freq[BLOCK_SIZE + i] = Complex32::new(val, 0.0);
            }
            self.fft
                .process_with_scratch(&mut self.e_freq, &mut self.scratch);
            self.update_spectral_telemetry(false, true);
            return;
        }

        // 10. Compute linear error & linear echo spectra in frequency domain: FFT([0_N, x(n)])
        for (i, &err_val) in out_err_block.iter().enumerate().take(BLOCK_SIZE) {
            self.e_freq[i] = Complex32::default();
            self.e_freq[BLOCK_SIZE + i] = Complex32::new(err_val, 0.0);
        }
        self.fft
            .process_with_scratch(&mut self.e_freq, &mut self.scratch);
        self.fft
            .process_with_scratch(&mut self.d_hat_freq, &mut self.scratch);

        if is_diverging {
            // Protect KWS and upstream speech by passing raw mic through during transitional divergence,
            // while keeping linear e_freq intact below so NLMS can self-correct before streak reset.
            out_err_block.copy_from_slice(mic_block);
            self.energy_err = 0.9 * self.energy_err + 0.1 * e_mic;
        } else {
            // 11. Apply Non-linear Residual Echo Suppression (RES Wiener Post-Filter)
            self.res.apply(
                &self.e_freq,
                &self.d_hat_freq,
                is_double_talk,
                is_warmup,
                out_err_block,
            );

            // 11b. Aggregate 32 display bands (250 Hz/band) & 6 standard bands from linear spectra
            self.update_spectral_telemetry(is_double_talk, is_warmup);

            // 12. Update final error energy for ERLE and telemetry metrics
            let e_block_energy: f32 = out_err_block.iter().map(|&s| s * s).sum();
            self.energy_err = 0.9 * self.energy_err + 0.1 * e_block_energy;
        }

        // 13. Weight adaptation (Constrained Partitioned Frequency-Domain LMS):
        if has_ref && !is_double_talk {
            self.adapted_blocks = self.adapted_blocks.saturating_add(1);

            let mu = self.config.step_size;
            let eps = dynamic_reg;

            for k in 0..NUM_PARTITIONS {
                let x_k = &self.x_freq[k];
                // Compute unconstrained gradient in frequency domain: phi_k(f) = mu * conj(X_k(f)) * E(f) / (P_total(f) + eps)
                for (i, x_val) in x_k.iter().enumerate().take(FFT_SIZE) {
                    let norm_factor = mu / (self.power_spectrum[i] + eps);
                    self.fft_in_out[i] = x_val.conj() * self.e_freq[i] * norm_factor;
                }

                // Transform gradient to time domain
                self.ifft
                    .process_with_scratch(&mut self.fft_in_out, &mut self.scratch);

                // Apply time-domain constraint: zero-out the last N samples to eliminate circular aliasing
                for i in 0..BLOCK_SIZE {
                    self.fft_in_out[i] = Complex32::new(self.fft_in_out[i].re * ifft_scale, 0.0);
                    self.fft_in_out[BLOCK_SIZE + i] = Complex32::default();
                }

                // Transform constrained gradient back to frequency domain
                self.fft
                    .process_with_scratch(&mut self.fft_in_out, &mut self.scratch);

                // Update partition weights
                let w_k = &mut self.w_freq[k];
                for (w_bin, grad_bin) in w_k.iter_mut().zip(&self.fft_in_out) {
                    *w_bin += *grad_bin;
                }
            }
        }
    }

    /// Echo Return Loss Enhancement (ERLE in dB):
    /// ERLE = 10 * log10(E_mic / E_error).
    /// Typically 20 .. 35 dB during single-talk echo cancellation.
    pub fn current_erle_db(&self) -> f32 {
        if self.energy_err < 1e-9 || self.energy_mic < 1e-9 {
            0.0
        } else {
            10.0 * (self.energy_mic / self.energy_err).log10()
        }
    }

    pub fn energy_metrics(&self) -> (f32, f32, f32) {
        (self.energy_mic, self.energy_ref, self.energy_err)
    }

    pub fn is_double_talk(&self) -> bool {
        self.last_double_talk
    }

    pub fn adapted_blocks(&self) -> usize {
        self.adapted_blocks
    }

    pub fn spectral_telemetry(&self) -> ([f32; 32], [f32; 32], [f32; 6]) {
        let mut band_erle = [0.0f32; 6];
        for (i, erle_slot) in band_erle.iter_mut().enumerate() {
            let b = self.band_before_pwr[i];
            let a = self.band_after_pwr[i];
            if b > 1e-10 && a > 1e-12 {
                *erle_slot = 10.0 * (b / a).log10();
            }
        }
        (self.spectrum_before_db, self.spectrum_after_db, band_erle)
    }

    fn update_spectral_telemetry(&mut self, is_double_talk: bool, is_warmup: bool) {
        // Parseval scaling for FFT([0_N, s_N]) with N=256 active samples (amplitude 1.0 -> power 0.5 -> 0 dBFS)
        const PWR_SCALE: f32 = 1.0 / 32768.0;
        let gains = self.res.active_gains(is_double_talk, is_warmup);
        let mut bin_before_sum = [0.0f32; 32];
        let mut bin_after_sum = [0.0f32; 32];
        let mut cur_bands_before = [0.0f32; 6];
        let mut cur_bands_after = [0.0f32; 6];

        for k in 1..=BLOCK_SIZE {
            let y_pwr = (self.e_freq[k] + self.d_hat_freq[k]).norm_sqr() * PWR_SCALE;
            let g = gains.map_or(1.0, |gs| gs[k]);
            let a_pwr = self.e_freq[k].norm_sqr() * g * g * PWR_SCALE;

            let disp_idx = ((k - 1) / 8).min(31);
            bin_before_sum[disp_idx] += y_pwr;
            bin_after_sum[disp_idx] += a_pwr;

            if (2..=5).contains(&k) {
                cur_bands_before[0] += y_pwr;
                cur_bands_after[0] += a_pwr;
            } else if (6..=15).contains(&k) {
                cur_bands_before[1] += y_pwr;
                cur_bands_after[1] += a_pwr;
            } else if (16..=47).contains(&k) {
                cur_bands_before[2] += y_pwr;
                cur_bands_after[2] += a_pwr;
            } else if (48..=127).contains(&k) {
                cur_bands_before[3] += y_pwr;
                cur_bands_after[3] += a_pwr;
            } else if k >= 128 {
                cur_bands_before[4] += y_pwr;
                cur_bands_after[4] += a_pwr;
            }
            if k >= 2 {
                cur_bands_before[5] += y_pwr;
                cur_bands_after[5] += a_pwr;
            }
        }

        for i in 0..32 {
            let db_b = 10.0 * bin_before_sum[i].max(1e-12).log10();
            let db_a = 10.0 * bin_after_sum[i].max(1e-12).log10();
            self.spectrum_before_db[i] = 0.65 * self.spectrum_before_db[i] + 0.35 * db_b;
            self.spectrum_after_db[i] = 0.65 * self.spectrum_after_db[i] + 0.35 * db_a;
        }
        for i in 0..6 {
            self.band_before_pwr[i] = 0.9 * self.band_before_pwr[i] + 0.1 * cur_bands_before[i];
            self.band_after_pwr[i] = 0.9 * self.band_after_pwr[i] + 0.1 * cur_bands_after[i];
        }
    }
}
