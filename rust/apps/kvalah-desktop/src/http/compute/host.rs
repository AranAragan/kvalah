use super::*;
use kvalah_governor::Sensors;

pub(super) fn activity() -> Sensors {
    let observed = kvalah_platform::host_activity();
    Sensors {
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
