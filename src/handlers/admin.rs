use crate::config::AppConfig;
use crate::key_pool::KeyPool;
use crate::middleware::check_admin;
use crate::models::{AddKeyRequest, ErrorResponse, UpdateKeyRequest};
use actix_web::{web, HttpRequest, HttpResponse};

pub async fn list_keys(req: HttpRequest, pool: web::Data<KeyPool>, config: web::Data<AppConfig>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    let status = pool.status().await.map_err(|e| ErrorResponse::from_db(e, "list_provider_keys"))?;
    Ok(HttpResponse::Ok().json(status))
}

pub async fn add_key(req: HttpRequest, pool: web::Data<KeyPool>, config: web::Data<AppConfig>, body: web::Json<AddKeyRequest>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    let add_req = body.into_inner();
    // 校验 Provider 是否在已知列表中
    let (is_known, _) = crate::provider_registry::validate_provider(&add_req.provider);
    if !is_known {
        tracing::warn!(provider = %add_req.provider, "Adding key with unknown provider");
    }
    let info = pool.add_key(add_req).await.map_err(|e| ErrorResponse::from_db(e, "add_provider_key"))?;
    tracing::warn!(action = "add_provider_key", key_id = %info.id, provider = %info.provider, "Admin operation: provider key added");
    Ok(HttpResponse::Created().json(&info))
}

pub async fn update_key(req: HttpRequest, pool: web::Data<KeyPool>, config: web::Data<AppConfig>, path: web::Path<String>, body: web::Json<UpdateKeyRequest>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    let path_str = path.into_inner();
    match pool.update_key(&path_str, body.into_inner()).await.map_err(|e| ErrorResponse::from_db(e, "update_provider_key"))? {
        Some(info) => {
            tracing::warn!(action = "update_provider_key", key_id = %path_str, "Admin operation: provider key updated");
            Ok(HttpResponse::Ok().json(&info))
        }
        None => Err(ErrorResponse::new("Key not found", "not_found")),
    }
}

pub async fn delete_key(req: HttpRequest, pool: web::Data<KeyPool>, config: web::Data<AppConfig>, path: web::Path<String>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    let id = path.into_inner();
    if pool.remove_key(&id).await.map_err(|e| ErrorResponse::from_db(e, "delete_provider_key"))? {
        tracing::warn!(action = "delete_provider_key", key_id = %id, "Admin operation: provider key deleted");
        Ok(HttpResponse::NoContent().finish())
    } else {
        Err(ErrorResponse::new("Key not found", "not_found"))
    }
}

pub async fn health(req: HttpRequest, config: web::Data<AppConfig>, pool: web::Data<KeyPool>, user_key_pool: web::Data<crate::user_key::UserKeyPool>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    let pk = pool.status().await.map_err(|e| ErrorResponse::from_db(e, "health_check"))?;
    let uk = user_key_pool.list_keys().await.map_err(|e| ErrorResponse::from_db(e, "health_check"))?;
    let enc = pool.encryption_status().await.map_err(|e| ErrorResponse::from_db(e, "health_check"))?;
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "status": "ok",
        "active_provider_keys": pk.active_keys,
        "total_provider_keys": pk.total_keys,
        "active_user_keys": uk.iter().filter(|k| k.enabled).count(),
        "total_user_keys": uk.len(),
        "encryption": {
            "total_keys": enc.total_keys,
            "legacy_encrypted": enc.legacy_encrypted,
            "envelope_encrypted": enc.envelope_encrypted,
            "current_kek_version": enc.current_kek_version,
        }
    })))
}

// ── 密钥轮换和加密管理端点 ──

/// 获取加密状态
pub async fn encryption_status(req: HttpRequest, pool: web::Data<KeyPool>, config: web::Data<AppConfig>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    let status = pool.encryption_status().await.map_err(|e| ErrorResponse::from_db(e, "encryption_status"))?;
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "encryption": {
            "total_keys": status.total_keys,
            "legacy_encrypted": status.legacy_encrypted,
            "envelope_encrypted": status.envelope_encrypted,
            "current_kek_version": status.current_kek_version,
            "kms_type": "local",
        },
        "recommendations": if status.legacy_encrypted > 0 {
            vec![format!("{} 个 Key 仍使用旧版加密，建议执行迁移", status.legacy_encrypted)]
        } else {
            vec![]
        }
    })))
}

/// 迁移旧版加密数据到信封加密
pub async fn migrate_encryption(req: HttpRequest, pool: web::Data<KeyPool>, config: web::Data<AppConfig>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    tracing::warn!(action = "migrate_encryption", "Admin operation: encryption migration started");
    let result = pool.migrate_to_envelope().await.map_err(|e| ErrorResponse::from_db(e, "migrate_encryption"))?;
    tracing::warn!(
        action = "migrate_encryption",
        total = result.total,
        migrated = result.migrated,
        failed = result.failed,
        "Admin operation: encryption migration completed"
    );
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "total": result.total,
        "migrated": result.migrated,
        "failed": result.failed,
        "message": if result.failed == 0 {
            "迁移完成，所有 Key 已升级到信封加密"
        } else {
            "迁移完成，部分 Key 迁移失败，请检查日志"
        }
    })))
}
