use super::*;
use serde::Deserialize;

const ADMIN_PAUSE_MS: u64 = 120_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum State {
    Running,
    PauseRequested,
    Paused,
    ResumeRequested,
    Cancelled,
    RestartRequired,
}

impl State {
    pub(crate) fn terminal(self) -> bool {
        matches!(self, Self::Cancelled | Self::RestartRequired)
    }
}

#[derive(Serialize)]
pub(crate) struct Control {
    id: String,
    device: String,
    kind: String,
    pub(crate) state: State,
    revision: u64,
    hold_until: Option<u64>,
    reason: Option<String>,
    changed_at: u64,
}

impl Control {
    pub(super) fn evaluation_restart_revision(&self, device: &DeviceId) -> Option<u64> {
        (self.kind == "evaluation"
            && self.device == device.as_str()
            && self.state == State::RestartRequired
            && self.revision > 0)
            .then_some(self.revision)
    }

    pub(crate) fn read(db: &Connection, id: &str, at: u64) -> Result<Option<Self>> {
        let raw = db.query_row("SELECT device,kind,state,revision,hold_until,reason,changed_at FROM fusion_assignment_controls_v1 WHERE id=?",
            [id], |r| Ok((r.get(0)?,r.get(1)?,r.get::<_,String>(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?)))
            .optional().map_err(sql_error)?;
        let Some((device, kind, state, revision, hold_until, reason, changed_at)) = raw else {
            return Ok(None);
        };
        let mut control = Self {
            id: id.into(),
            device,
            kind,
            state: serde_json::from_value(json!(state)).map_err(|_| {
                err(
                    ErrorCode::HashMismatch,
                    "invalid persisted evaluation control state",
                )
            })?,
            revision,
            hold_until,
            reason,
            changed_at,
        };
        if matches!(
            control.state,
            State::PauseRequested | State::Paused | State::ResumeRequested
        ) && control.hold_until.is_some_and(|end| end <= at)
        {
            control.update(db, State::RestartRequired, Some("ADMIN_PAUSE_DEADLINE"), at)?;
        }
        Ok(Some(control))
    }

    fn update(
        &mut self,
        db: &Connection,
        state: State,
        reason: Option<&str>,
        at: u64,
    ) -> Result<()> {
        let state_text = serde_json::to_value(state)
            .map_err(|_| err(ErrorCode::InvalidSchema, "invalid control state"))?;
        db.execute("UPDATE fusion_assignment_controls_v1 SET state=?,revision=?,hold_until=?,reason=?,changed_at=? WHERE id=?",
            params![state_text.as_str(),self.revision,self.hold_until,reason,at,self.id]).map_err(sql_error)?;
        self.state = state;
        self.reason = reason.map(str::to_owned);
        self.changed_at = at;
        Ok(())
    }

    pub(crate) fn create(
        db: &Connection,
        id: &str,
        device: &DeviceId,
        kind: &str,
        at: u64,
    ) -> Result<()> {
        db.execute(
            "INSERT INTO fusion_assignment_controls_v1 VALUES (?,?,?,'RUNNING',0,NULL,NULL,?)",
            params![id, device.as_str(), kind, at],
        )
        .map_err(sql_error)?;
        Ok(())
    }

    pub(crate) fn command(&mut self, db: &Connection, action: &str, at: u64) -> Result<()> {
        let (from, to, reason) = match action {
            "pause" => (Some(State::Running), State::PauseRequested, "ADMIN_PAUSE"),
            "resume" => (Some(State::Paused), State::ResumeRequested, "ADMIN_RESUME"),
            "cancel" => (None, State::Cancelled, "ADMIN_CANCEL"),
            _ => {
                return Err(err(
                    ErrorCode::InvalidSchema,
                    "invalid evaluation control command",
                ));
            }
        };
        if self.state == to || action == "pause" && self.state == State::Paused {
            return Ok(());
        }
        if self.state.terminal() || from.is_some_and(|state| state != self.state) {
            return Err(err(
                ErrorCode::InvalidTransition,
                "evaluation cannot take that command",
            ));
        }
        self.revision += 1;
        if action == "pause" {
            self.hold_until = Some(at + ADMIN_PAUSE_MS);
        }
        self.update(db, to, Some(reason), at)
    }

    pub(crate) fn boundary(
        mut self,
        db: &Connection,
        ack: &Value,
        at: u64,
        admit: impl FnOnce() -> Result<Option<&'static str>>,
    ) -> Result<Value> {
        if ack["revision"] == self.revision {
            if self.state == State::PauseRequested && ack["state"] == "PAUSED" {
                self.update(db, State::Paused, Some("ADMIN_PAUSE"), at)?;
            }
            if self.state == State::ResumeRequested && ack["state"] == "RUNNING" {
                if let Some(code) = admit()? {
                    let mut value = record_value(&self)?;
                    value["admission"] = json!(code);
                    return Ok(value);
                }
                self.hold_until = None;
                self.update(db, State::Running, None, at)?;
            }
        }
        record_value(&self)
    }

    pub(crate) fn restart(&mut self, db: &Connection, reason: &str, at: u64) -> Result<()> {
        if !self.state.terminal() {
            self.revision += 1;
            self.update(db, State::RestartRequired, Some(reason), at)?;
        }
        Ok(())
    }
}
