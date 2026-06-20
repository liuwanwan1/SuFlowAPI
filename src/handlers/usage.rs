use crate::config::AppConfig;
use crate::middleware::check_admin;
use crate::models::{AlertListResponse, ErrorResponse};
use crate::usage_tracker::UsageTracker;
use actix_web::{web, HttpRequest, HttpResponse};

pub async fn usage_report(req: HttpRequest, tracker: web::Data<UsageTracker>, config: web::Data<AppConfig>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    let report = tracker.usage_report().await.map_err(|e| ErrorResponse::from_db(e, "usage_report"))?;
    Ok(HttpResponse::Ok().json(report))
}

pub async fn key_usage(req: HttpRequest, tracker: web::Data<UsageTracker>, config: web::Data<AppConfig>, path: web::Path<String>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    match tracker.snapshot(&path.into_inner()).await.map_err(|e| ErrorResponse::from_db(e, "key_usage_snapshot"))? {
        Some(s) => Ok(HttpResponse::Ok().json(&s)),
        None => Err(ErrorResponse::new("Key not found", "not_found")),
    }
}

pub async fn key_records(req: HttpRequest, tracker: web::Data<UsageTracker>, config: web::Data<AppConfig>, path: web::Path<String>, query: web::Query<RecordQuery>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    let limit = query.limit.unwrap_or(50).min(1000);
    let records = tracker.recent_records(&path.into_inner(), limit).await.map_err(|e| ErrorResponse::from_db(e, "key_records"))?;
    Ok(HttpResponse::Ok().json(&records))
}

#[derive(serde::Deserialize)]
pub struct RecordQuery { pub limit: Option<i64> }

pub async fn active_alerts(req: HttpRequest, tracker: web::Data<UsageTracker>, config: web::Data<AppConfig>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    let alerts = tracker.active_alerts().await.map_err(|e| ErrorResponse::from_db(e, "active_alerts"))?;
    Ok(HttpResponse::Ok().json(AlertListResponse { active_count: alerts.len(), alerts }))
}

pub async fn key_alerts(req: HttpRequest, tracker: web::Data<UsageTracker>, config: web::Data<AppConfig>, path: web::Path<String>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    let alerts = tracker.key_alerts(&path.into_inner()).await.map_err(|e| ErrorResponse::from_db(e, "key_alerts"))?;
    Ok(HttpResponse::Ok().json(alerts))
}

pub async fn ack_alert(req: HttpRequest, tracker: web::Data<UsageTracker>, config: web::Data<AppConfig>, path: web::Path<(String, i64)>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    let (key_id, idx) = path.into_inner();
    if tracker.acknowledge_alert(&key_id, idx).await.map_err(|e| ErrorResponse::from_db(e, "acknowledge_alert"))? {
        Ok(HttpResponse::Ok().json(serde_json::json!({"status": "acknowledged"})))
    } else {
        Err(ErrorResponse::new("Alert not found", "not_found"))
    }
}
