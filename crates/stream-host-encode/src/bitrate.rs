//! Transport-agnostic congestion-aware bitrate and dynamic RS-FEC controllers driven by `PathMetrics`.

use std::time::{Duration, Instant};
use stream_host_core::PathMetrics;

pub struct BitrateController {
    ceiling_kbps: u32,
    floor_kbps: u32,
    current_kbps: u32,
    last_sample: Instant,
    prev_sent: u64,
    prev_lost: u64,
    prev_cong: u64,
    initialized: bool,
    healthy_streak: u8,
}

impl BitrateController {
    pub fn new(ceiling_kbps: u32) -> Self {
        let ceiling = ceiling_kbps.clamp(400, 100_000);
        let floor = (ceiling / 3).clamp(400, 1_000).min(ceiling);
        Self {
            ceiling_kbps: ceiling,
            floor_kbps: floor,
            current_kbps: ceiling,
            last_sample: Instant::now(),
            prev_sent: 0,
            prev_lost: 0,
            prev_cong: 0,
            initialized: false,
            healthy_streak: 0,
        }
    }

    pub fn current_kbps(&self) -> u32 {
        self.current_kbps
    }

    pub fn on_idr_requested(&mut self) -> Option<u32> {
        self.healthy_streak = 0;
        let next = ((self.current_kbps * 4) / 5).max(self.floor_kbps);
        if next < self.current_kbps {
            self.current_kbps = next;
            Some(next)
        } else {
            None
        }
    }

    pub fn poll(&mut self, path: &PathMetrics, fec_pct: u8, has_audio: bool) -> Option<u32> {
        if self.last_sample.elapsed() < Duration::from_millis(500) {
            return None;
        }
        self.last_sample = Instant::now();

        if !self.initialized {
            self.prev_sent = path.sent_packets;
            self.prev_lost = path.lost_packets;
            self.prev_cong = path.congestion_events;
            self.initialized = true;
            return None;
        }

        let delta_sent = path.sent_packets.saturating_sub(self.prev_sent);
        let delta_lost = path.lost_packets.saturating_sub(self.prev_lost);
        let _delta_cong = path.congestion_events.saturating_sub(self.prev_cong);
        self.prev_sent = path.sent_packets;
        self.prev_lost = path.lost_packets;
        self.prev_cong = path.congestion_events;

        if delta_sent < 30 {
            return None;
        }

        let rtt_s = path.rtt.as_secs_f64().max(0.001);
        let queue_delay = path.rtt.saturating_sub(path.min_rtt);
        let loss_congested = delta_lost.saturating_mul(100) >= delta_sent.saturating_mul(3);
        let delay_congested =
            queue_delay > Duration::from_millis(80) && queue_delay.as_secs_f64() > rtt_s * 0.55;
        let congested = loss_congested || delay_congested;

        let budget_kbps = if delta_sent >= 60 {
            let cwnd_kbps = (path.cwnd as f64 * 8.0) / (rtt_s * 1000.0);
            let audio_reserve = if has_audio { 160.0 } else { 0.0 };
            let overhead_mul = 1.0 + f64::from(fec_pct) / 100.0;
            ((cwnd_kbps * 0.88 - audio_reserve).max(0.0) / overhead_mul) as u32
        } else {
            0
        };

        self.step(congested, budget_kbps)
    }

    fn step(&mut self, congested: bool, budget_kbps: u32) -> Option<u32> {
        let next = if congested {
            self.healthy_streak = 0;
            let cut = (self.current_kbps * 3) / 4;
            let capped = if budget_kbps > 0 {
                cut.min(budget_kbps)
            } else {
                cut
            };
            capped.max(self.floor_kbps)
        } else {
            self.healthy_streak = self.healthy_streak.saturating_add(1);
            if self.healthy_streak < 10 {
                return None;
            }
            self.healthy_streak = 0;
            let boost = (self.current_kbps / 4).max(250);
            let raised = (self.current_kbps + boost).min(self.ceiling_kbps);
            if raised.saturating_mul(100) >= self.ceiling_kbps.saturating_mul(85) {
                self.ceiling_kbps
            } else {
                raised
            }
        };

        if next == self.current_kbps {
            return None;
        }
        let diff = next.abs_diff(self.current_kbps);
        if diff * 100 < self.current_kbps * 20
            && next != self.ceiling_kbps
            && next != self.floor_kbps
        {
            return None;
        }
        self.current_kbps = next;
        Some(next)
    }
}

/// Video RS-FEC policy: fixed percentage (`0..=25`) or loss-driven adaptive (`0..=max_pct`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FecMode {
    Fixed(u8),
    Auto { max_pct: u8 },
}

impl FecMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let s = raw.trim().to_ascii_lowercase();
        if s == "auto" {
            return Ok(Self::Auto { max_pct: 20 });
        }
        if let Some(rest) = s.strip_prefix("auto:") {
            let max_pct: u8 = rest
                .parse()
                .map_err(|_| format!("invalid auto FEC cap '{raw}' (expected 0..=25)"))?;
            if max_pct > 25 {
                return Err(format!("FEC cap {max_pct} exceeds protocol limit 25"));
            }
            return Ok(Self::Auto { max_pct });
        }
        let pct: u8 = s
            .parse()
            .map_err(|_| format!("invalid FEC value '{raw}' (expected 0..=25, auto, or auto:MAX)"))?;
        if pct > 25 {
            return Err(format!("FEC percentage {pct} exceeds protocol limit 25"));
        }
        Ok(Self::Fixed(pct))
    }

    pub fn initial_pct(self) -> u8 {
        match self {
            Self::Fixed(p) => p.min(25),
            Self::Auto { max_pct } => 5u8.min(max_pct.min(25)),
        }
    }

    pub fn max_pct(self) -> u8 {
        match self {
            Self::Fixed(p) => p.min(25),
            Self::Auto { max_pct } => max_pct.min(25),
        }
    }

    pub fn describe(self) -> String {
        match self {
            Self::Fixed(p) => format!("{p}%"),
            Self::Auto { max_pct } => format!("auto:{max_pct}%"),
        }
    }
}

pub struct FecController {
    mode: FecMode,
    current_pct: u8,
    last_sample: Instant,
    prev_sent: u64,
    prev_lost: u64,
    initialized: bool,
    clean_streak: u8,
}

impl FecController {
    pub fn new(mode: FecMode) -> Self {
        Self {
            mode,
            current_pct: mode.initial_pct(),
            last_sample: Instant::now(),
            prev_sent: 0,
            prev_lost: 0,
            initialized: false,
            clean_streak: 0,
        }
    }

    pub fn current_pct(&self) -> u8 {
        self.current_pct
    }

    pub fn on_idr_requested(&mut self) -> Option<u8> {
        let FecMode::Auto { max_pct } = self.mode else {
            return None;
        };
        let cap = max_pct.min(25);
        self.clean_streak = 0;
        let next = (self.current_pct.saturating_add(5)).max(10.min(cap)).min(cap);
        if next != self.current_pct {
            self.current_pct = next;
            Some(next)
        } else {
            None
        }
    }

    pub fn poll(&mut self, path: &PathMetrics) -> Option<u8> {
        let FecMode::Auto { max_pct } = self.mode else {
            return None;
        };
        if self.last_sample.elapsed() < Duration::from_secs(1) {
            return None;
        }
        self.last_sample = Instant::now();

        if !self.initialized {
            self.prev_sent = path.sent_packets;
            self.prev_lost = path.lost_packets;
            self.initialized = true;
            return None;
        }

        let delta_sent = path.sent_packets.saturating_sub(self.prev_sent);
        let delta_lost = path.lost_packets.saturating_sub(self.prev_lost);
        self.prev_sent = path.sent_packets;
        self.prev_lost = path.lost_packets;

        if delta_sent < 25 {
            return None;
        }

        self.step_loss(delta_sent, delta_lost, max_pct.min(25))
    }

    fn step_loss(&mut self, delta_sent: u64, delta_lost: u64, cap: u8) -> Option<u8> {
        let loss_permille = delta_lost.saturating_mul(1000) / delta_sent.max(1);
        let next = if loss_permille >= 30 {
            self.clean_streak = 0;
            self.current_pct.saturating_add(8).min(cap)
        } else if loss_permille >= 10 {
            self.clean_streak = 0;
            self.current_pct.saturating_add(5).min(cap)
        } else if delta_lost > 0 {
            self.clean_streak = 0;
            self.current_pct.max(5u8.min(cap)).min(cap)
        } else {
            self.clean_streak = self.clean_streak.saturating_add(1);
            if self.clean_streak >= 5 {
                self.clean_streak = 0;
                self.current_pct.saturating_sub(5)
            } else {
                self.current_pct
            }
        };

        if next != self.current_pct {
            self.current_pct = next;
            Some(next)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn congestion_drops_and_clean_path_recovers() {
        let mut bc = BitrateController::new(2200);
        assert_eq!(bc.current_kbps(), 2200);
        let dropped = bc.step(true, 1500).expect("must reduce on congestion");
        assert_eq!(dropped, 1500);
        for _ in 0..9 {
            assert_eq!(bc.step(false, 4000), None);
        }
        let up = bc.step(false, 4000).expect("must recover after 10 healthy intervals");
        assert_eq!(up, 2200);
    }

    #[test]
    fn idr_request_steps_down_bounded_by_floor() {
        let mut bc = BitrateController::new(2200);
        for _ in 0..10 {
            let _ = bc.on_idr_requested();
        }
        assert!(bc.current_kbps() >= 400);
        assert!(bc.current_kbps() < 2200);
    }

    #[test]
    fn auto_fec_ramps_up_on_loss_and_decays_to_zero_on_clean_lan() {
        assert_eq!(FecMode::parse("auto").unwrap(), FecMode::Auto { max_pct: 20 });
        assert_eq!(FecMode::parse("auto:15").unwrap(), FecMode::Auto { max_pct: 15 });
        assert_eq!(FecMode::parse("10").unwrap(), FecMode::Fixed(10));
        assert!(FecMode::parse("30").is_err());

        let mut fc = FecController::new(FecMode::Auto { max_pct: 20 });
        assert_eq!(fc.current_pct(), 5);
        assert_eq!(fc.step_loss(100, 4, 20), Some(13));
        assert_eq!(fc.step_loss(100, 5, 20), Some(20));
        for _ in 0..4 {
            assert_eq!(fc.step_loss(100, 0, 20), None);
        }
        assert_eq!(fc.step_loss(100, 0, 20), Some(15));
    }
}
