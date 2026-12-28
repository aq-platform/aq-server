use super::*;
use aq_server::milestones::{
    Limits,
    present::{File, Present, store, validate_text},
};
use base64::{Engine, engine::general_purpose::STANDARD};

fn hand_in() -> Present {
    Present { api_version:1, attempt_id:None, headline:"Customers can place orders".into(), summary:"Customers can now complete checkout themselves. This removes a manual handoff and makes purchases faster.".into(), demo_url:Some("https://example.test/demo".into()), files:vec![], dependency_findings: vec![] }
}
#[test]
fn milestone_text_is_scoped_and_obeys_settings() {
    let own = Uuid::new_v4();
    let mut q = hand_in();
    let mut limits = Limits::default();
    assert!(validate_text(&q, own, &limits).is_ok());
    q.attempt_id = Some(Uuid::new_v4());
    assert!(matches!(
        validate_text(&q, own, &limits),
        Err(aq_server::error::AppError::Forbidden(_))
    ));
    q.attempt_id = Some(own);
    q.demo_url = Some("http://example.test".into());
    assert!(validate_text(&q, own, &limits).is_err());
    q.demo_url = None;
    limits.headline_chars = 4;
    assert!(validate_text(&q, own, &limits).is_err());
    q.headline = "Now".into();
    assert!(validate_text(&q, own, &limits).is_ok());
    q.summary = " ".into();
    assert!(validate_text(&q, own, &limits).is_err());
}
#[test]
fn milestone_startup_is_conditional_and_executive() {
    assert_eq!(aq_server::milestones::startup(None), "");
    let policy = aq_dashboard_contract::feedback_contract::CapturePolicy {
        revision: "1".into(),
        requirements: vec![],
    };
    let text = aq_server::milestones::startup(Some(&policy));
    for expected in [
        "aq result present",
        "high-level executive",
        "no file names, commit IDs or test names",
        "Summary only",
    ] {
        assert!(text.contains(expected));
    }
    assert!(Limits::default().valid());
    assert!(
        !Limits {
            media_count: 9,
            ..Limits::default()
        }
        .valid()
    );
}

#[tokio::test]
async fn milestone_stages_png_mp4_attaches_and_satisfies_evidence() {
    Box::pin(presentation_flow()).await;
}
async fn presentation_flow() {
    use std::os::unix::fs::PermissionsExt;
    let (mut f, start, report) = prepare(true, false).await;
    let root = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let mut config = (*f.state.config).clone();
    config.result_media = Some(aq_result_media::config::MediaConfig {
        root: root.path().into(),
        storage_id: Uuid::new_v4(),
        uploads_enabled: true,
    });
    f.state.config = Arc::new(config);
    let pool = f.db.pool().await;
    let project = f.selection.lineage.project_id;
    let task = f.selection.lineage.task_id;
    let attempt = report.binding.attempt_id;
    let requirements:Vec<_> = [("capture-1","image"),("capture-2","video")].into_iter().map(|(id,kind)| json!({"id":id,"policy_revision":"1","kind":kind,"scenario":id,"steps":[],"viewport":{"width_css":1280,"height_css":720,"dpr_milli":1000},"environment":"milestone","count":1,"required":true,"applicability":"always","gate_binding":"delivery_playbook"})).collect();
    sqlx::query("INSERT INTO result_task_policies(project_id,task_id,revision,requirements) VALUES($1,$2,1,$3)").bind(project).bind(task).bind(json!(requirements)).execute(&pool).await.unwrap();
    let policy = aq_server::milestones::policy(&pool, project, task)
        .await
        .unwrap()
        .unwrap();
    let startup = aq_server::milestones::startup(Some(&policy));
    assert!(startup.contains("- capture-1: 1 image — capture-1"));
    assert!(startup.contains("- capture-2: 1 video — capture-2"));
    let mut q = hand_in();
    q.files = vec![File {
        requirement_id: "capture-1".into(),
        filename: "screen.png".into(),
        data_base64: STANDARD.encode(super::super::media_owner::png()),
    }];
    store(&f.state, project, attempt, q).await.unwrap();
    let mut bad = hand_in();
    bad.files = vec![File {
        requirement_id: "capture-2".into(),
        filename: "wrong.mp4".into(),
        data_base64: STANDARD.encode(b"wrong type"),
    }];
    assert!(
        format!(
            "{:?}",
            store(&f.state, project, attempt, bad).await.unwrap_err()
        )
        .contains("invalid video")
    );
    let mut huge = hand_in();
    huge.files = vec![File {
        requirement_id: "capture-1".into(),
        filename: "large.png".into(),
        data_base64: STANDARD.encode(vec![0; Limits::default().image_bytes + 1]),
    }];
    assert!(
        format!(
            "{:?}",
            store(&f.state, project, attempt, huge).await.unwrap_err()
        )
        .contains("byte limit")
    );
    let mut q = hand_in();
    q.headline = "Customers can finish checkout immediately".into();
    q.summary =
        "Customers can now order without waiting for staff. This makes checkout faster.".into();
    q.files = vec![File {
        requirement_id: "capture-2".into(),
        filename: "demo.mp4".into(),
        data_base64: STANDARD.encode(aq_result_media::synthetic_mp4(320, 240, 2500)),
    }];
    let staged = store(&f.state, project, attempt, q).await.unwrap();
    assert_eq!(staged["media_count"], 2);
    let auth = context(&f).await;
    stopped::record(&f.state, &auth, &native_started::stop_request(&start))
        .await
        .unwrap();
    let receipt = results::record(&f.state, &auth, &report).await.unwrap();
    let app = aq_server::build_admin_router(f.state.clone());
    let path = format!(
        "/api/v1/results/{}/revisions/{}",
        report.report_id,
        receipt.report_digest.as_str()
    );
    let (status, detail) = send(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let presentation = &detail["data"]["presentation"];
    assert_eq!(
        presentation["headline"],
        "Customers can finish checkout immediately"
    );
    assert_eq!(
        presentation["summary"],
        "Customers can now order without waiting for staff. This makes checkout faster."
    );
    assert_eq!(presentation["demo_url"], "https://example.test/demo");
    let mut media_types: Vec<_> = presentation["media"]
        .as_array()
        .unwrap()
        .iter()
        .map(|receipt| receipt["variants"]["render"]["mime"].as_str().unwrap())
        .collect();
    media_types.sort_unstable();
    assert_eq!(media_types, ["image/png", "video/mp4"]);
    assert_eq!(
        detail["data"]["assessment"]["artifacts"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        detail["data"]["assessment"]["evidence"]["satisfied"], true,
        "{detail}"
    );
    let complete: bool = sqlx::query_scalar("SELECT milestone_handin_complete($1,$2)")
        .bind(report.report_id)
        .bind((f.state.clock)().timestamp_millis())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(complete);
    assert!(store(&f.state, project, attempt, hand_in()).await.is_err());
    sqlx::query("INSERT INTO result_task_policies(project_id,task_id,revision,requirements,active) VALUES($1,$2,2,'[]',false)").bind(project).bind(task).execute(&pool).await.unwrap();
    assert!(
        aq_server::milestones::policy(&pool, project, task)
            .await
            .unwrap()
            .is_none()
    );
    // Clearing current task policy never changes the result's pinned evidence.
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT milestone_handin_complete($1,$2)")
            .bind(report.report_id)
            .bind((f.state.clock)().timestamp_millis())
            .fetch_one(&pool)
            .await
            .unwrap()
    );
}

#[test]
fn milestone_file_validation_uses_settings_and_the_existing_codecs() {
    use aq_server::milestones::present::validate_file;
    let png = super::super::media_owner::png();
    let mut file = File {
        requirement_id: "capture-1".into(),
        filename: "capture.png".into(),
        data_base64: STANDARD.encode(&png),
    };
    let mut limits = Limits::default();
    assert_eq!(validate_file(&file, "image", &limits).unwrap(), png);
    assert!(validate_file(&file, "video", &limits).is_err());
    limits.image_bytes = png.len() - 1;
    assert!(
        matches!(validate_file(&file,"image",&limits),Err(aq_server::error::AppError::BadRequest(message)) if message.contains("byte limit"))
    );
    file.filename = "capture.mp4".into();
    let mp4 = aq_result_media::synthetic_mp4(320, 240, 2500);
    file.data_base64 = STANDARD.encode(&mp4);
    assert_eq!(validate_file(&file, "video", &limits).unwrap(), mp4);
    file.data_base64 = STANDARD.encode(b"incorrect type");
    assert!(validate_file(&file, "video", &limits).is_err());
}
