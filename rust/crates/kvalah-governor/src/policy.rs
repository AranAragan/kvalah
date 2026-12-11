use kvalah_core::{ErrorCode, KvalahError, Result};
use serde::{Deserialize, Serialize};

pub const GIB: u64 = 1 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    Gentle,
    Custom,
    Full,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub revision: u32,
    pub profile: Profile,
    pub gpu_target_pct: u8,
    pub cpu_target_pct: u8,
    pub daily_hours: f64,
    pub extended_hours: bool,
    pub only_idle: bool,
    pub idle_minutes: f64,
    pub only_ac: bool,
    pub pause_on_games: bool,
    pub pause_on_local_ai: bool,
    pub pause_on_fullscreen: bool,
    pub min_free_vram_gib: f64,
    pub min_free_ram_gib: f64,
    /// Explicit reserve for signed Storage assignments. Older policies have
    /// no role-specific setting and continue to use the common floor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_free_ram_mib: Option<u32>,
    pub max_worker_mem_gib: Option<f64>,
    pub temp_limit_c: f64,
    pub temp_hysteresis_c: f64,
    pub battery_floor_pct: f64,
    pub daily_traffic_mb: f64,
    pub lan_traffic_mb: Option<f64>,
    pub wan_traffic_mb: Option<f64>,
    pub allow_metered: bool,
    pub quiet_hours: Option<(u16, u16)>,
    pub strict_activity: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            revision: 0,
            profile: Profile::Gentle,
            gpu_target_pct: 10,
            cpu_target_pct: 10,
            daily_hours: 4.0,
            extended_hours: false,
            only_idle: true,
            idle_minutes: 5.0,
            only_ac: true,
            pause_on_games: true,
            pause_on_local_ai: true,
            pause_on_fullscreen: false,
            min_free_vram_gib: 1.5,
            min_free_ram_gib: 2.0,
            storage_free_ram_mib: None,
            max_worker_mem_gib: None,
            temp_limit_c: 80.0,
            temp_hysteresis_c: 5.0,
            battery_floor_pct: 50.0,
            daily_traffic_mb: 1024.0,
            lan_traffic_mb: None,
            wan_traffic_mb: None,
            allow_metered: false,
            quiet_hours: None,
            strict_activity: false,
        }
    }
}

impl Policy {
    pub fn validate(&self) -> Result<()> {
        let pct = |n: u8| n <= 100 && n.is_multiple_of(5);
        let daily_max = if self.extended_hours { 24.0 } else { 12.0 };
        let traffic = |n| (10.0..=1_000_000.0).contains(&n);
        if !pct(self.gpu_target_pct)
            || !pct(self.cpu_target_pct)
            || !(1.0..=daily_max).contains(&self.daily_hours)
            || (self.gpu_target_pct > 50 || self.cpu_target_pct > 50 || self.daily_hours > 12.0)
                && self.profile != Profile::Full
            || !(1.0..=120.0).contains(&self.idle_minutes)
            || !(0.0..=64.0).contains(&self.min_free_vram_gib)
            || !(0.0..=256.0).contains(&self.min_free_ram_gib)
            || self
                .storage_free_ram_mib
                .is_some_and(|mib| !(1024..=262_144).contains(&mib))
            || self
                .max_worker_mem_gib
                .is_some_and(|n| !(1.0..=256.0).contains(&n))
            || !(50.0..=95.0).contains(&self.temp_limit_c)
            || !(1.0..=20.0).contains(&self.temp_hysteresis_c)
            || !(10.0..=100.0).contains(&self.battery_floor_pct)
            || !traffic(self.daily_traffic_mb)
            || !self.lan_traffic_mb.is_none_or(traffic)
            || !self.wan_traffic_mb.is_none_or(traffic)
            || self
                .quiet_hours
                .is_some_and(|(a, b)| a >= 1440 || b >= 1440)
        {
            return Err(KvalahError::new(
                ErrorCode::InvalidSchema,
                "invalid local compute policy",
            ));
        }
        Ok(())
    }

    pub fn cpu_threads(&self, logical: u32) -> u32 {
        (u64::from(logical) * u64::from(self.cpu_target_pct) / 100).max(1) as u32
    }

    pub fn ram_reserve_bytes(&self) -> u64 {
        (self.min_free_ram_gib * GIB as f64).ceil() as u64
    }

    pub fn storage_reserve_bytes(&self) -> u64 {
        self.storage_free_ram_mib
            .map_or_else(|| self.ram_reserve_bytes(), |mib| u64::from(mib) << 20)
    }
}
