use super::*;
use kvalah_governor::Sensors;

pub(super) fn platform_default_policy() -> Policy {
    Policy {
        pause_on_games: kvalah_platform::game_supported(),
        ..Policy::default()
    }
}

pub(super) fn activity() -> Sensors {
    let observed = kvalah_platform::host_activity();
    Sensors {
        #[cfg(target_os = "macos")]
        thermal_severe: !kvalah_platform::background_thermal_ready(),
        on_battery: observed.on_battery.value(),
        battery_pct: observed.battery_percent.value(),
        idle_s: observed.idle_seconds.value(),
        game: observed.game.value(),
        fullscreen: observed.fullscreen.value().unwrap_or_default(),
        ..Sensors::default()
    }
}

pub(super) fn require_game(policy: &Policy) -> ApiResult<()> {
    if !kvalah_platform::game_supported() && policy.pause_on_games {
        let mut error = ApiError::blocked("HOST_GAME_SENSOR_UNSUPPORTED");
        error.detail = Some(
            "Платформа не предоставляет датчик игры. Проверьте правило «Пауза во время игр» в расширенной политике участия."
                .into(),
        );
        error.diagnostics = Some(json!({
            "sensor":"game","status":"unsupported","scope":["preparation","evaluation","transfer","delivery"],
            "action":"review_activity_policy","preference_changed":false
        }));
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_default_matches_host_but_explicit_saved_game_policy_is_preserved() {
        let default = platform_default_policy();
        assert_eq!(default.pause_on_games, kvalah_platform::game_supported());
        assert!(require_game(&default).is_ok());
        if !kvalah_platform::game_supported() {
            assert!(activity().game.is_none());
        }
        let saved = serde_json::to_vec(&Policy {
            pause_on_games: true,
            ..default
        })
        .unwrap();
        let saved: Policy = serde_json::from_slice(&saved).unwrap();
        assert!(saved.pause_on_games);
        assert_eq!(
            require_game(&saved).is_ok(),
            kvalah_platform::game_supported()
        );
    }
}
