pub const MAX_DELIVERY_ATTEMPTS: u8 = 3;

#[derive(Debug, Clone, Default)]
pub struct DeliveryAttemptBudget {
    pub delivery_keys: Vec<String>,
    pub prior_attempts: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryAttemptOutcome {
    pub attempts_consumed: u8,
    pub stop_delivery_replay: bool,
}

impl Default for DeliveryAttemptOutcome {
    fn default() -> Self {
        Self {
            attempts_consumed: 1,
            stop_delivery_replay: false,
        }
    }
}
