use super::{
    model_assets,
    participation::domain,
    preparation::{self, LocalContext},
    *,
};
use kvalah_core::ErrorCode;

pub(super) struct Job {
    token: String,
    pub stop: CancellationToken,
    pub task: JoinHandle<()>,
}

fn status(phase: &str, state: &str, reason: Option<&str>) -> Value {
    json!({"phase":phase,"status":state,"reason":reason,"at":clock()})
}

enum Outcome {
    Ready(Box<preparation::Setup>),
    Offer(model_assets::Offer),
}

async fn summary(
    app: &App,
    plan: &model_assets::Plan,
    stop: &CancellationToken,
) -> ApiResult<model_assets::Offer> {
    let root = app.profile.join(plan.cache());
    let plan = plan.clone();
    let stop = stop.clone();
    tokio::task::spawn_blocking(move || model_assets::offer(&root, &plan, &stop))
        .await
        .map_err(|_| unavailable())?
}

fn approved(prefs: &Preferences, offer: &model_assets::Offer) -> bool {
    offer.bytes == 0
        || prefs
            .setup
            .approval
            .as_ref()
            .is_some_and(|a| a.id == offer.id && a.bytes >= offer.bytes)
}

async fn transfer(
    app: &App,
    token: &str,
    prefs: &Preferences,
    plan: &model_assets::Plan,
    offer: &model_assets::Offer,
    stop: &CancellationToken,
) -> ApiResult<PathBuf> {
    model_assets::obtain(app, prefs, plan, offer, stop, |completed, total| {
        if let Ok(mut inner) = app.compute.inner.try_lock()
            && inner
                .setup_job
                .as_ref()
                .is_some_and(|job| job.token == token)
        {
            inner.preferences.setup.preparation["bytes"] = json!(completed);
            inner.preferences.setup.preparation["total_bytes"] = json!(total);
        }
    })
    .await
}

async fn activate_stage(
    app: &App,
    token: &str,
    phase: &str,
    stop: &CancellationToken,
) -> ApiResult<()> {
    let mut inner = app.compute.inner.lock().await;
    if stop.is_cancelled()
        || !inner.preferences.participation.automatic()
        || inner.setup_job.as_ref().is_none_or(|j| j.token != token)
    {
        return Err(domain(ErrorCode::Stopped, "Setup was cancelled"));
    }
    inner.preferences.setup.preparation = status(phase, "running", None);
    Ok(())
}

impl DesktopCompute {
    pub(super) fn start_onboarding(&self, app: &Arc<App>, inner: &mut Inner) -> ApiResult<()> {
        if !inner.preferences.participation.automatic() {
            return Err(domain(
                ErrorCode::ConsentRequired,
                "Accept automatic setup for the project",
            ));
        }
        if inner.setup_job.is_some() {
            return Ok(());
        }
        let mut prefs = inner.preferences.clone();
        prefs.setup.requested = true;
        prefs.setup.preparation = status("approval", "running", None);
        Self::save(app, &prefs)?;
        inner.preferences = prefs.clone();
        let token = id()?;
        let stop = app.shutdown.child_token();
        let task = tokio::spawn({
            let app = app.clone();
            let token = token.clone();
            let stop = stop.clone();
            async move {
                let result = prepare(&app, &token, prefs, &stop).await;
                finish(&app, &token, result).await;
            }
        });
        inner.setup_job = Some(Job { token, stop, task });
        Ok(())
    }

    pub(super) fn onboarding_action(
        &self,
        app: &Arc<App>,
        inner: &mut Inner,
        route: &str,
        body: &Value,
    ) -> ApiResult<()> {
        match route {
            "onboarding/retry" => self.start_onboarding(app, inner),
            "onboarding/cancel" => {
                inner.cancel_setup();
                let mut prefs = inner.preferences.clone();
                prefs.setup.clear_request();
                prefs.setup.preparation = status("approval", "cancelled", Some("STOPPED"));
                Self::save(app, &prefs)?;
                inner.preferences = prefs;
                Ok(())
            }
            "onboarding/download" => {
                if !inner.preferences.participation.automatic() {
                    return Err(domain(
                        ErrorCode::ConsentRequired,
                        "Setup consent is required",
                    ));
                }
                let offer = inner
                    .preferences
                    .setup
                    .offer
                    .as_ref()
                    .filter(|offer| {
                        body["id"] == offer.id && body["bytes"].as_u64() == Some(offer.bytes)
                    })
                    .ok_or_else(|| {
                        domain(
                            ErrorCode::DownloadApproval,
                            "Confirm the current transfer and exact byte count",
                        )
                    })?;
                if inner.setup_job.is_some() {
                    return Err(domain(ErrorCode::Conflict, "Setup is still running"));
                }
                let mut prefs = inner.preferences.clone();
                prefs.setup.approval = Some(model_assets::Approval {
                    id: offer.id.clone(),
                    bytes: offer.bytes,
                });
                Self::save(app, &prefs)?;
                inner.preferences = prefs;
                self.start_onboarding(app, inner)
            }
            _ => Err(invalid()),
        }
    }
}

async fn prepare(
    app: &Arc<App>,
    token: &str,
    mut prefs: Preferences,
    stop: &CancellationToken,
) -> ApiResult<Outcome> {
    let context = LocalContext::new(&app.compute, app, &prefs)?.for_background_setup();
    context.check_activity_support()?;
    {
        let mut inner = app.compute.inner.lock().await;
        app.compute.connect_worker(app, &mut inner).await?;
    }
    let ready=tokio::time::timeout(Duration::from_secs(45),async {
        loop {
            let inner=app.compute.inner.lock().await;
            let view=inner.preferences.participation.link_view(inner.worker.as_ref());
            if view["device_state"]=="revoked" {return Err(domain(ErrorCode::Revoked,"Registration revoked"));}
            if view["device_state"]=="active" && view["connected"]==true {return Ok(());}
            drop(inner);
            tokio::select! {_=stop.cancelled()=>return Err(domain(ErrorCode::Stopped,"Setup cancelled")),
                _=tokio::time::sleep(Duration::from_millis(250))=>{}}
        }
    }).await;
    ready.map_err(|_| {
        domain(
            ErrorCode::PendingApproval,
            "The Coordinator has not approved this Worker",
        )
    })??;
    let (runtimes, models) = preparation::candidates(&app.compute, app, &prefs.setup)?;
    let test = prefs.setup.profile_id == preparation::TEST_PROFILE;
    let backend = prefs
        .setup
        .runtime
        .as_ref()
        .map(|r| r.backend.clone())
        .unwrap_or_else(|| {
            if test {
                "mock"
            } else if cfg!(target_os = "macos") {
                "mlx"
            } else {
                "cuda"
            }
            .to_owned()
        });
    activate_stage(app, token, "runtime", stop).await?;
    let mut runtime = None;
    for python in runtimes {
        if stop.is_cancelled() {
            return Err(domain(ErrorCode::Stopped, "Setup cancelled"));
        }
        match preparation::probe(context.clone(), python, backend.clone(), stop.clone()).await {
            Ok(result) => {
                runtime = Some(result);
                break;
            }
            Err(error) if error.code == Some("CONFLICT") => return Err(error),
            Err(_) => {}
        }
    }
    if runtime.is_none() {
        let bootstrap = preparation::bootstrap().ok_or_else(|| {
            domain(
                ErrorCode::RuntimeRequired,
                "A trusted Python 3.12 bootstrap is required",
            )
        })?;
        let plan = model_assets::runtime_plan(app, &backend)?;
        let offer = summary(app, &plan, stop).await?;
        if !approved(&prefs, &offer) {
            return Ok(Outcome::Offer(offer));
        }
        let wheels = transfer(app, token, &prefs, &plan, &offer, stop).await?;
        let installed =
            preparation::create_runtime(context.clone(), bootstrap, &plan, wheels, stop.clone())
                .await?;
        runtime = Some(
            preparation::probe(context.clone(), installed, backend.clone(), stop.clone()).await?,
        );
    }
    prefs.setup.runtime = runtime;
    activate_stage(app, token, "model", stop).await?;
    let mut model = None;
    for directory in models {
        if stop.is_cancelled() {
            return Err(domain(ErrorCode::Stopped, "Setup cancelled"));
        }
        match preparation::verify_model(
            context.clone(),
            &prefs.setup,
            directory,
            None,
            stop.clone(),
        )
        .await
        {
            Ok(result) if result.architecture_ok => {
                model = Some(result);
                break;
            }
            Err(error) if matches!(error.code, Some("PAUSED" | "CONFLICT")) => return Err(error),
            _ => {}
        }
    }
    if model.is_none() {
        let variant = match backend.as_str() {
            "mock" => "mock",
            "torch-cpu-test" => "cpu-test",
            "mlx" => "mlx-4bit",
            _ => "cuda-nf4",
        };
        let assets = app
            .compute
            .fixture(app)?
            .worker
            .and_then(|w| w.model_assets);
        let plan =
            model_assets::download_plan(&prefs.setup.profile_id, variant, assets, stop).await?;
        let offer = summary(app, &plan, stop).await?;
        if !approved(&prefs, &offer) {
            return Ok(Outcome::Offer(offer));
        }
        activate_stage(app, token, "integrity", stop).await?;
        let directory = transfer(app, token, &prefs, &plan, &offer, stop).await?;
        model = Some(
            preparation::verify_model(context.clone(), &prefs.setup, directory, None, stop.clone())
                .await?,
        );
    }
    prefs.setup.model = model;
    activate_stage(app, token, "preflight", stop).await?;
    if !prefs.setup.verified_preflight() {
        prefs.setup.preflight =
            preparation::preflight(context, &prefs.setup, 256, stop.clone()).await?;
    }
    if !prefs.setup.verified_preflight() {
        return Err(domain(
            ErrorCode::PreflightFailed,
            "Model preflight did not pass",
        ));
    }
    Ok(Outcome::Ready(Box::new(prefs.setup)))
}

fn publish_preparation(
    current: &mut Preferences,
    prepared: Preferences,
    save: impl FnOnce(&Preferences) -> ApiResult<()>,
) -> bool {
    if let Err(error) = save(&prepared) {
        let phase = current.setup.preparation["phase"]
            .as_str()
            .unwrap_or("approval");
        current.setup.preparation = status(
            phase,
            "blocked",
            error.code.or(ApiError::store_failed().code),
        );
        return false;
    }
    *current = prepared;
    true
}

async fn finish(app: &App, token: &str, outcome: ApiResult<Outcome>) {
    let mut inner = app.compute.inner.lock().await;
    if inner
        .setup_job
        .as_ref()
        .is_none_or(|job| job.token != token)
    {
        return;
    }
    let Some(job) = inner.setup_job.take() else {
        return;
    };
    if job.stop.is_cancelled() || !inner.preferences.participation.automatic() {
        return;
    }
    let mut prefs = inner.preferences.clone();
    match outcome {
        Ok(Outcome::Ready(mut setup)) => {
            setup.clear_request();
            setup.preparation = status("preflight", "ready", None);
            prefs.setup = *setup;
            prefs.participation.enabled = true;
        }
        Ok(Outcome::Offer(offer)) => {
            let phase = if offer.kind == "runtime" {
                "runtime"
            } else {
                "model"
            };
            prefs.setup.offer = Some(offer);
            prefs.setup.preparation = status(phase, "blocked", Some("DOWNLOAD_APPROVAL"));
        }
        Err(error) => {
            let phase = prefs.setup.preparation["phase"]
                .as_str()
                .unwrap_or("approval");
            prefs.setup.preparation = status(
                phase,
                if error.code == Some("PENDING_APPROVAL") {
                    "waiting"
                } else {
                    "blocked"
                },
                error.code,
            );
        }
    }
    if !publish_preparation(&mut inner.preferences, prefs, |prepared| {
        DesktopCompute::save(app, prepared)
    }) {
        return;
    }
    if inner.preferences.setup.mock_ready() {
        if inner.stop_worker().await.is_err() {
            return;
        }
        if app
            .compute
            .reconcile_participation(app, &mut inner)
            .await
            .is_err()
        {
            inner.preferences.setup.preparation =
                status("preflight", "blocked", Some("UNAVAILABLE"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_preparation_save_is_terminal_and_preserves_retry_settings() {
        let mut current = Preferences::default();
        current.setup.requested = true;
        current.setup.preparation = status("preflight", "running", None);
        current.setup.approval = Some(model_assets::Approval {
            id: "fixture".into(),
            bytes: 81,
        });
        let mut prepared = current.clone();
        prepared.setup.clear_request();
        prepared.setup.preparation = status("preflight", "ready", None);
        prepared.participation.enabled = true;

        assert!(!publish_preparation(&mut current, prepared.clone(), |_| {
            Err(ApiError::internal())
        }));
        assert_eq!(current.setup.preparation["phase"], "preflight");
        assert_eq!(current.setup.preparation["status"], "blocked");
        assert_eq!(current.setup.preparation["reason"], "DESKTOP_STORE_FAILED");
        assert!(!current.participation.enabled);
        assert!(current.setup.requested);
        assert_eq!(current.setup.approval.as_ref().unwrap().bytes, 81);

        assert!(publish_preparation(&mut current, prepared, |_| Ok(())));
        assert_eq!(current.setup.preparation["status"], "ready");
        assert!(current.participation.enabled);
        assert!(current.setup.approval.is_none());
    }
}
