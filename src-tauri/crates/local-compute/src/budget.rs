/// All memory quantities are bytes, including partial layers and driver overhead.
pub const MIB: u64 = 1 << 20;
pub(crate) const GIB: u64 = 1024 * MIB;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    Discrete,
    Unified,
}

/// A fresh reading from the adapter that the inference backend will use.
#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct VramBudget {
    /// Stable physical adapter identity within this process.
    #[serde(skip)]
    pub adapter_id: u128,
    pub kind: MemoryKind,
    /// Physical VRAM or unified memory capacity (or a conservative heap limit).
    pub total: u64,
    /// Currently available to this process, after driver/other application use.
    pub free: u64,
}

impl VramBudget {
    /// The static cap counts all reservations. Live headroom also accounts for
    /// loads still in flight, whose allocations may not yet appear in the driver.
    pub fn available(self, reserved: u64, pending: u64) -> u64 {
        self.available_with_limit(reserved, pending, u64::MAX)
    }

    pub(crate) fn available_with_limit(self, reserved: u64, pending: u64, limit: u64) -> u64 {
        let percent = match self.kind {
            MemoryKind::Discrete => 75u128,
            MemoryKind::Unified => 60,
        };
        let cap = ((u128::from(self.total) * percent / 100) as u64).min(limit);
        cap.saturating_sub(reserved)
            .min(self.free.saturating_sub(512 * MIB).saturating_sub(pending))
    }
}

pub trait VramProbe: Send + Sync {
    /// Return None if the selected device or its live memory telemetry is unavailable.
    fn sample(&self) -> Option<VramBudget>;
}
