//! QUIC congestion-aware dynamic bitrate controller (modeled on 0WD0/stream-host/src/bitrate.rs)
//! using `quinn::Connection::stats()` RTT inflation, packet loss, and congestion events.

use quinn::Connection;
use std::time::{Duration, Instant};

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

    /// Immediately step down bitrate when the client reports frame loss via REQUEST_IDR so the
    /// recovery IDR + following motion frames do not re-overflow a constrained WAN uplink.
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

    /// Periodically sample QUIC path stats (every 500 ms) and return a new target bitrate when needed.
    pub fn poll(&mut self, conn: &Connection, fec_pct: u8, has_audio: bool) -> Option<u32> {
        if self.last_sample.elapsed() < Duration::from_millis(500) {
            return None;
        }
        self.last_sample = Instant::now();

        let stats = conn.stats();
        let path = stats.path;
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
            // Static / app-limited desktop: do not ratchet bitrate down or up on idle silence.
            return None;
        }

        let rtt_s = path.rtt.as_secs_f64().max(0.001);
        let queue_delay = path.rtt.saturating_sub(path.min_rtt);
        // Public broadband/Wi-Fi paths routinely exhibit 20-45 ms RTT jitter with zero loss.
        // Only treat path as congested on real packet loss >= 3% or sustained bufferbloat > 80 ms.
        let loss_congested = delta_lost.saturating_mul(100) >= delta_sent.saturating_mul(3);
        let delay_congested =
            queue_delay > Duration::from_millis(80) && queue_delay.as_secs_f64() > rtt_s * 0.55;
        let congested = loss_congested || delay_congested;

        // Only trust cwnd bandwidth estimate when actually sending at significant rate (>= 60 pkts/500ms);
        // otherwise use a simple multiplicative decrease (20%) to avoid app-limited cwnd collapse.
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
            // Snap cleanly to ceiling when within 15% so NVENC doesn't pay a second reconfig IDR
            // for a tiny final step (e.g., 2062 -> 2200 kbps).
            if raised.saturating_mul(100) >= self.ceiling_kbps.saturating_mul(85) {
                self.ceiling_kbps
            } else {
                raised
            }
        };

        if next == self.current_kbps {
            return None;
        }
        // Avoid noisy reconfigurations (<20%, which trigger NVENC reconfig IDR) unless hitting bounds.
        let diff = next.abs_diff(self.current_kbps);
        if diff * 100 < self.current_kbps * 20 && next != self.ceiling_kbps && next != self.floor_kbps
        {
            return None;
        }
        self.current_kbps = next;
        Some(next)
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
        // Needs 10 clean intervals before ramping back up.
        for _ in 0..9 {
            assert_eq!(bc.step(false, 4000), None);
        }
        let up = bc.step(false, 4000).expect("must recover after 10 healthy intervals");
        // 1500 -> +375 = 1875 >= 85% of 2200 -> snaps directly to ceiling 2200 in one step.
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
}
