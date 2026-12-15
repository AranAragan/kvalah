//! A wake-up hint for an already admitted operation. Never grants permission.
//! The caller rechecks ownership, fresh telemetry and the current lease at wake.
#[derive(Debug, Eq, PartialEq)]
pub struct StepWindow {
    pub wait_reason: Option<&'static str>,
    pub next_check_ms: u64,
    pub earliest_permit_ms: Option<u64>,
}

pub fn step_window(pending: bool, reachable: bool, duty_ms: u64, remaining_ms: u64) -> StepWindow {
    let wait_reason = if !reachable {
        Some("RENEW_UNCONFIRMED")
    } else if pending && duty_ms > 0 {
        Some("GPU_DUTY_CYCLE")
    } else {
        None
    };
    // While Python holds an unanswered permit request it cannot advance. Stop
    // interrupts the sleep separately. Do not issue a hint outside this grant.
    let next = match (pending, reachable, duty_ms) {
        (true, false, _) => 250,
        (true, true, 1..) => duty_ms.min(250),
        _ => 20,
    };
    StepWindow {
        wait_reason,
        next_check_ms: next.min(remaining_ms),
        earliest_permit_ms: (pending && reachable && duty_ms < remaining_ms).then_some(duty_ms),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounds_wake_by_existing_authority() {
        for remaining in [0, 1, 20, 50, 250, 400, 131398, u64::MAX] {
            for rest in [0, 1, 131398, u64::MAX] {
                let h = step_window(true, true, rest, remaining);
                assert!(h.next_check_ms <= remaining.min(250));
                assert_eq!(h.earliest_permit_ms, (rest < remaining).then_some(rest));
                assert_eq!(
                    step_window(true, false, rest, remaining).earliest_permit_ms,
                    None
                );
                assert_eq!(
                    step_window(false, true, rest, remaining).earliest_permit_ms,
                    None
                );
            }
        }
    }
    #[test]
    fn idle_sidecar_requires_no_twenty_ms_poll() {
        let h = step_window(true, true, 131398, 200000);
        assert_eq!(
            (h.wait_reason, h.next_check_ms, h.earliest_permit_ms),
            (Some("GPU_DUTY_CYCLE"), 250, Some(131398))
        );
        assert_eq!(step_window(true, true, 7, 80).next_check_ms, 7);
        assert_eq!(step_window(true, false, 0, 80).next_check_ms, 80);
        assert_eq!(step_window(false, true, 100, 200).next_check_ms, 20);
    }
}
