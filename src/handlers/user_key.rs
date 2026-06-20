use crate::config::AppConfig;
use crate::middleware::check_admin;
use crate::models::{CreateUserKeyRequest, ErrorResponse, UpdateUserKeyRequest, UserKeyListResponse};
use crate::user_key::UserKeyPool;
use actix_web::{web, HttpRequest, HttpResponse};

pub async fn list_user_keys(req: HttpRequest, pool: web::Data<UserKeyPool>, config: web::Data<AppConfig>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    let keys = pool.list_keys().await.map_err(|e| ErrorResponse::from_db(e, "list_user_keys"))?;
    Ok(HttpResponse::Ok().json(UserKeyListResponse { keys }))
}

pub async fn create_user_key(req: HttpRequest, pool: web::Data<UserKeyPool>, config: web::Data<AppConfig>, body: web::Json<CreateUserKeyRequest>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    let info = pool.create_key(body.into_inner()).await.map_err(|e| ErrorResponse::from_db(e, "create_user_key"))?;
    tracing::warn!(action = "create_user_key", key_id = %info.id, label = %info.label, "Admin operation: user key created");
    Ok(HttpResponse::Created().json(&info))
}

pub async fn update_user_key(req: HttpRequest, pool: web::Data<UserKeyPool>, config: web::Data<AppConfig>, path: web::Path<String>, body: web::Json<UpdateUserKeyRequest>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    let path_str = path.into_inner();
    match pool.update_key(&path_str, body.into_inner()).await.map_err(|e| ErrorResponse::from_db(e, "update_user_key"))? {
        Some(info) => {
            tracing::warn!(action = "update_user_key", key_id = %path_str, "Admin operation: user key updated");
            Ok(HttpResponse::Ok().json(&info))
        }
        None => Err(ErrorResponse::new("User key not found", "not_found")),
    }
}

pub async fn delete_user_key(req: HttpRequest, pool: web::Data<UserKeyPool>, config: web::Data<AppConfig>, path: web::Path<String>) -> Result<HttpResponse, ErrorResponse> {
    check_admin(&req, &config)?;
    let id = path.into_inner();
    if pool.delete_key(&id).await.map_err(|e| ErrorResponse::from_db(e, "delete_user_key"))? {
        tracing::warn!(action = "delete_user_key", key_id = %id, "Admin operation: user key deleted");
        Ok(HttpResponse::NoContent().finish())
    } else {
        Err(ErrorResponse::new("User key not found", "not_found"))
    }
}
