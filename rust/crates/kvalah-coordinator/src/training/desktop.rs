use super::*;

impl Coordinator {
    /// Run-level control uses the same transaction and fencing as a Worker renewal.
    pub async fn desktop_control_training(&self, id: String, action: String) -> Result<Value> {
        let now = self.clock.clone();
        self.training_write(move |db, _| {
            let at = now();
            let run = active_run(db, &id)?;
            let invalid = || err(ErrorCode::InvalidTransition, "Fusion run cannot take that command");
            let (status, expert_from, expert_to) = match (run.status.as_str(), action.as_str()) {
                ("RUNNING", "pause") => {
                    let live: bool = db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM leases WHERE run=? AND state='leased' AND expiry>?)",
                        params![id, at], |row|row.get(0),
                    ).map_err(sql_error)?;
                    if live { return Err(err(ErrorCode::InvalidTransition,"Pause the active assignment at a safe boundary")); }
                    ("PAUSED", Some("TRAINING"), Some("PAUSED"))
                }
                ("PAUSED", "resume") => {
                    if run.expires <= at { return Err(err(ErrorCode::Stale,"Confirmed Fusion round expired while paused")); }
                    ("RUNNING", Some("PAUSED"), Some("TRAINING"))
                }
                ("RUNNING", "stop") => ("STOPPED", Some("TRAINING"), Some("REJECTED")),
                ("PAUSED", "stop") => ("STOPPED", Some("PAUSED"), Some("REJECTED")),
                ("EVALUATING", "pause") => ("PAUSED_EVALUATION", None, None),
                ("PAUSED_EVALUATION", "resume") => ("EVALUATING", None, None),
                ("EVALUATING" | "PAUSED_EVALUATION", "stop") => ("STOPPED", Some("EVALUATING"), Some("REJECTED")),
                ("STOPPED", "stop") | ("PAUSED", "pause") | ("PAUSED_EVALUATION", "pause") => {
                    return Ok(json!({"id":id,"status":run.status}));
                }
                _ => return Err(invalid()),
            };
            if let (Some(from), Some(to)) = (expert_from,expert_to) {
                if db.execute("UPDATE experts SET status=? WHERE id=? AND status=?",params![to,run.expert,from]).map_err(sql_error)? != 1 {
                    return Err(invalid());
                }
                db.execute("INSERT INTO expert_events(expert,status,created) VALUES (?,?,?)",params![run.expert,to,at]).map_err(sql_error)?;
            }
            if matches!(status, "PAUSED" | "STOPPED") {
                let mut stmt=db.prepare("SELECT id FROM leases WHERE run=? AND state='leased'").map_err(sql_error)?;
                let leased=stmt.query_map([&id],|row|row.get::<_,String>(0)).map_err(sql_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(sql_error)?;
                for lease in leased {
                    if let Some(mut control)=Control::read(db,&lease,at)? && !control.state.terminal(){
                        if status=="PAUSED" {control.restart(db,"RUN_LEVEL_PAUSE",at)?;}
                        else {control.command(db,"cancel",at)?;}
                    }
                }
                db.execute("UPDATE leases SET state='cancelled' WHERE run=? AND state='leased'",[&id]).map_err(sql_error)?;
                if status=="STOPPED" {
                    db.execute("UPDATE leases SET state='cancelled',result=json_set(COALESCE(result,'{}'),'$.status','cancelled')
                        WHERE run=? AND state='accepted'",[&id]).map_err(sql_error)?;
                }
            }
            if db.execute("UPDATE runs SET status=?,failure=NULL WHERE id=? AND status=?",params![status,id,run.status]).map_err(sql_error)? != 1 {
                return Err(invalid());
            }
            Ok(json!({"id":id,"status":status,"round":run.config["round"],"accepted_position":run.config["acceptedPosition"]}))
        }).await
    }

    pub async fn desktop_control_training_assignment(
        &self,
        id: String,
        device: DeviceId,
        action: String,
    ) -> Result<Value> {
        let authority = self.identity.clone();
        let now = self.clock.clone();
        self.training_write(move |db, coord| {
            let at = now();
            let d = Device::get(coord, &device, false)?;
            let stored = lease(db, &id, &device, &authority)?;
            authorized(db, &stored, &d, at, false)?;
            let mut control = Control::read(db, &id, at)?.ok_or_else(|| {
                err(
                    ErrorCode::NotFound,
                    "training assignment control is unavailable",
                )
            })?;
            control.command(db, &action, at)?;
            if control.state.terminal() {
                db.execute(
                    "UPDATE leases SET state='cancelled' WHERE id=? AND state='leased'",
                    [id],
                )
                .map_err(sql_error)?;
            }
            value(&control)
        })
        .await
    }
}
