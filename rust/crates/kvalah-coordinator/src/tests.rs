use super::*;
use bytes::Bytes;
use ed25519_dalek::pkcs8::EncodePrivateKey;
use http::{Request, StatusCode};
use kvalah_storage::Backend;

fn identity() -> LabIdentity {
    let pair = SigningKey::from_bytes(&[17; 32]);
    let seed = pair.to_pkcs8_der().unwrap();
    LabIdentity::from_pkcs8(
        "proj-000000000001".into(),
        &STANDARD.encode(seed.as_bytes()),
    )
    .unwrap()
}

#[tokio::test]
async fn authority_writer_recovers_after_failed_transaction_and_stops_cleanly() {
    let temp = kvalah_platform::private_tempdir().unwrap();
    let profile = Profile::create(&temp.path().join("isolated"), Backend::Rust).unwrap();
    let app = Coordinator::open(profile.clone(), identity(), Arc::new(|| 100_000))
        .await
        .unwrap();
    assert!(app.ready());
    let rival = Coordinator::open(profile, identity(), Arc::new(|| 100_000)).await;
    assert_eq!(rival.err().unwrap().code, ErrorCode::Conflict);
    app.write(|tx| {
        let pages: u32 = tx
            .pragma_query_value(None, "page_count", |r| r.get(0))
            .map_err(sql_error)?;
        tx.pragma_update(None, "max_page_count", pages)
            .map_err(sql_error)?;
        Ok(())
    })
    .await
    .unwrap();
    let fault = app.write(|tx| {
        tx.execute("INSERT INTO audit_log(ts,actor,action,details) VALUES(1,'admin','full-test',zeroblob(1048576))", [])
            .map_err(sql_error)?;
        Ok(())
    }).await.unwrap_err();
    assert_eq!(fault.code, ErrorCode::DiskSpace);
    let records: u64 = app
        .read(|tx| {
            tx.query_row(
                "SELECT COUNT(*) FROM audit_log WHERE action='full-test'",
                [],
                |r| r.get(0),
            )
            .map_err(sql_error)
        })
        .await
        .unwrap();
    assert_eq!(records, 0);
    app.stop();
    let ready = app
        .handle(Request::get("/v2/health/ready").body(Bytes::new()).unwrap())
        .await;
    assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
    let live = app
        .handle(Request::get("/v2/health/live").body(Bytes::new()).unwrap())
        .await;
    assert_eq!(live.status(), StatusCode::OK);
    let pairing = app
        .handle(Request::post("/v2/pair/start").body(Bytes::new()).unwrap())
        .await;
    assert_eq!(pairing.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[test]
fn laboratory_decoder_bounds_its_scopes() {
    use api::{Route, route};
    use http::Method;
    assert_eq!(
        route(&Method::PUT, "/v2/updates/upd-1/parts/1"),
        Route::Part("upd-1", 1)
    );
    assert_eq!(
        route(&Method::POST, "/v2/fusion/evaluation/claim"),
        Route::Unknown
    );
    assert_eq!(
        route(&Method::POST, "/v2/tasks/task-a/renew/"),
        Route::Unknown
    );
    assert_eq!(
        api::parse_body(b"[]").unwrap_err().code,
        ErrorCode::InvalidSchema
    );
}
