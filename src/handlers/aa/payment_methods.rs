use askama::Template;
use axum::{
    extract::{Extension, Path, State},
    http::{header, HeaderName, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    Form,
};
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine};
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set};
use serde::Deserialize;
use std::collections::HashMap;

use crate::{
    crypto,
    entity::{aa_payment_method, account, account_detail},
    AppState, SessionDek,
};

type HandlerResult<T> = Result<T, (StatusCode, String)>;

const MAX_QR_BYTES: usize = 2 * 1024 * 1024;

fn err500(error: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

fn bad_request(message: &str) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, message.to_string())
}

#[derive(Clone)]
pub(crate) struct PaymentMethodView {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) detail_text: String,
    pub(crate) has_qr: bool,
    pub(crate) qr_data_url: String,
    pub(crate) default_account_id: i64,
    pub(crate) default_account_name: String,
    pub(crate) is_default: bool,
}

#[derive(Clone)]
struct AccountSelectOption {
    id: i64,
    name: String,
    currency: String,
}

#[derive(Template)]
#[template(path = "aa_payment_methods.html")]
struct PaymentMethodsTemplate {
    methods: Vec<PaymentMethodView>,
    accounts: Vec<AccountSelectOption>,
    editing: Option<PaymentMethodView>,
}

#[derive(Deserialize)]
pub struct PaymentMethodForm {
    name: String,
    #[serde(default)]
    detail_text: String,
    #[serde(default)]
    qr_data_url: String,
    #[serde(default)]
    clear_qr: String,
    #[serde(default)]
    default_account_id: String,
    #[serde(default)]
    is_default: String,
}

fn checkbox_enabled(value: &str) -> bool {
    matches!(value.trim(), "true" | "1" | "on")
}

fn parse_optional_account_id(raw: &str) -> HandlerResult<Option<i64>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0" {
        return Ok(None);
    }
    let id = trimmed
        .parse::<i64>()
        .map_err(|_| bad_request("默认入账账户无效"))?;
    if id <= 0 {
        Ok(None)
    } else {
        Ok(Some(id))
    }
}

fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[0..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        Some("image/png")
    } else if bytes.len() >= 3 && bytes[0..3] == [0xFF, 0xD8, 0xFF] {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn decode_qr_data_url(raw: &str) -> HandlerResult<Option<(&'static str, String)>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let b64 = trimmed
        .split_once(";base64,")
        .map(|(_, data)| data)
        .unwrap_or(trimmed);
    let cleaned: String = b64.chars().filter(|ch| !ch.is_whitespace()).collect();
    if cleaned.len() > MAX_QR_BYTES * 2 {
        return Err(bad_request("收款码图片不能超过 2 MB"));
    }
    let bytes = BASE64_STANDARD
        .decode(cleaned.as_bytes())
        .map_err(|_| bad_request("收款码图片编码无效"))?;
    if bytes.is_empty() {
        return Err(bad_request("收款码图片不能为空"));
    }
    if bytes.len() > MAX_QR_BYTES {
        return Err(bad_request("收款码图片不能超过 2 MB"));
    }
    let mime = detect_image_mime(&bytes)
        .ok_or_else(|| bad_request("收款码图片仅支持 PNG、JPG 或 WebP 格式"))?;
    Ok(Some((mime, BASE64_STANDARD.encode(&bytes))))
}

async fn load_receivable_accounts(
    state: &AppState,
    dek: &crypto::Dek,
) -> HandlerResult<(Vec<AccountSelectOption>, HashMap<i64, String>)> {
    let accounts = account::Entity::find()
        .order_by_asc(account::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let details: HashMap<i64, account_detail::Model> = account_detail::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|item| (item.account_id, item))
        .collect();
    let names = crate::handlers::bills::account_display_names(dek, &accounts, &details);
    let options = accounts
        .into_iter()
        .filter(|item| item.kind != "investment")
        .map(|item| AccountSelectOption {
            id: item.id,
            name: names
                .get(&item.id)
                .cloned()
                .unwrap_or_else(|| "未命名账户".into()),
            currency: item.currency,
        })
        .collect();
    Ok((options, names))
}

pub(crate) async fn load_payment_methods(
    state: &AppState,
    dek: &crypto::Dek,
    include_qr_data_url: bool,
) -> HandlerResult<Vec<PaymentMethodView>> {
    let (_, names) = load_receivable_accounts(state, dek).await?;
    let rows = aa_payment_method::Entity::find()
        .order_by_desc(aa_payment_method::Column::IsDefault)
        .order_by_asc(aa_payment_method::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let mut views = Vec::with_capacity(rows.len());
    for row in rows {
        let name = crypto::decrypt_string(dek, &row.name);
        let detail_text = crypto::decrypt_string(dek, &row.detail_text);
        let has_qr = !row.qr_mime.is_empty() && !row.qr_image.is_empty();
        let qr_data_url = if has_qr && include_qr_data_url {
            let b64 = crypto::decrypt_string(dek, &row.qr_image);
            if b64.is_empty() {
                String::new()
            } else {
                format!("data:{};base64,{b64}", row.qr_mime)
            }
        } else {
            String::new()
        };
        let default_account_id = row.default_account_id.unwrap_or(0);
        let default_account_name = row
            .default_account_id
            .and_then(|id| names.get(&id).cloned())
            .unwrap_or_default();
        views.push(PaymentMethodView {
            id: row.id,
            name,
            detail_text,
            has_qr,
            qr_data_url,
            default_account_id,
            default_account_name,
            is_default: row.is_default,
        });
    }
    Ok(views)
}

async fn validate_receivable_account(
    state: &AppState,
    account_id: Option<i64>,
) -> HandlerResult<()> {
    let Some(id) = account_id else {
        return Ok(());
    };
    let found = account::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?;
    match found {
        Some(acc) if acc.kind != "investment" => Ok(()),
        _ => Err(bad_request("所选默认入账账户不存在或不可直接收款")),
    }
}

pub async fn list(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
) -> HandlerResult<Html<String>> {
    let (accounts, _) = load_receivable_accounts(&state, &dek).await?;
    let methods = load_payment_methods(&state, &dek, false).await?;
    let html = PaymentMethodsTemplate {
        methods,
        accounts,
        editing: None,
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn edit_form(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
) -> HandlerResult<Html<String>> {
    let (accounts, _) = load_receivable_accounts(&state, &dek).await?;
    let methods = load_payment_methods(&state, &dek, false).await?;
    let editing = methods
        .iter()
        .find(|item| item.id == id)
        .cloned()
        .ok_or_else(|| (StatusCode::NOT_FOUND, "收款方式不存在".into()))?;
    let html = PaymentMethodsTemplate {
        methods,
        accounts,
        editing: Some(editing),
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn create(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Form(form): Form<PaymentMethodForm>,
) -> HandlerResult<Redirect> {
    let name = form.name.trim();
    if name.is_empty() || name.chars().count() > 60 {
        return Err(bad_request("收款方式名称不能为空，且最多 60 字"));
    }
    let detail_text = form.detail_text.trim();
    if detail_text.chars().count() > 2000 {
        return Err(bad_request("收款文本说明不能超过 2000 字"));
    }
    let decoded_qr = decode_qr_data_url(&form.qr_data_url)?;
    if detail_text.is_empty() && decoded_qr.is_none() {
        return Err(bad_request(
            "请至少上传一张收款码图片，或填写纯文本收款信息",
        ));
    }
    let default_account_id = parse_optional_account_id(&form.default_account_id)?;
    validate_receivable_account(&state, default_account_id).await?;
    let now = Utc::now().naive_utc();
    let (qr_mime, qr_image) = match decoded_qr {
        Some((mime, b64)) => (mime.to_string(), crypto::encrypt(&dek, b64.as_bytes())),
        None => (String::new(), String::new()),
    };
    aa_payment_method::ActiveModel {
        name: Set(crypto::encrypt(&dek, name.as_bytes())),
        detail_text: Set(crypto::encrypt(&dek, detail_text.as_bytes())),
        qr_mime: Set(qr_mime),
        qr_image: Set(qr_image),
        default_account_id: Set(default_account_id),
        is_default: Set(checkbox_enabled(&form.is_default)),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&state.db)
    .await
    .map_err(err500)?;
    Ok(Redirect::to("/aa/payment-methods"))
}

pub async fn update(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
    Form(form): Form<PaymentMethodForm>,
) -> HandlerResult<Redirect> {
    let existing = aa_payment_method::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "收款方式不存在".into()))?;
    let name = form.name.trim();
    if name.is_empty() || name.chars().count() > 60 {
        return Err(bad_request("收款方式名称不能为空，且最多 60 字"));
    }
    let detail_text = form.detail_text.trim();
    if detail_text.chars().count() > 2000 {
        return Err(bad_request("收款文本说明不能超过 2000 字"));
    }
    let decoded_qr = decode_qr_data_url(&form.qr_data_url)?;
    let clear_qr = checkbox_enabled(&form.clear_qr);
    let (qr_mime, qr_image) = if let Some((mime, b64)) = decoded_qr {
        (mime.to_string(), crypto::encrypt(&dek, b64.as_bytes()))
    } else if clear_qr {
        (String::new(), String::new())
    } else {
        (existing.qr_mime.clone(), existing.qr_image.clone())
    };
    if detail_text.is_empty() && qr_mime.is_empty() {
        return Err(bad_request(
            "请至少保留一张收款码图片，或填写纯文本收款信息",
        ));
    }
    let default_account_id = parse_optional_account_id(&form.default_account_id)?;
    validate_receivable_account(&state, default_account_id).await?;
    let mut active: aa_payment_method::ActiveModel = existing.into();
    active.name = Set(crypto::encrypt(&dek, name.as_bytes()));
    active.detail_text = Set(crypto::encrypt(&dek, detail_text.as_bytes()));
    active.qr_mime = Set(qr_mime);
    active.qr_image = Set(qr_image);
    active.default_account_id = Set(default_account_id);
    active.is_default = Set(checkbox_enabled(&form.is_default));
    active.updated_at = Set(Utc::now().naive_utc());
    active.update(&state.db).await.map_err(err500)?;
    Ok(Redirect::to("/aa/payment-methods"))
}

pub async fn delete(State(state): State<AppState>, Path(id): Path<i64>) -> HandlerResult<Redirect> {
    aa_payment_method::Entity::delete_by_id(id)
        .exec(&state.db)
        .await
        .map_err(err500)?;
    Ok(Redirect::to("/aa/payment-methods"))
}

pub async fn qr_image(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
) -> HandlerResult<Response> {
    let method = aa_payment_method::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "收款方式不存在".into()))?;
    if method.qr_mime.is_empty() || method.qr_image.is_empty() {
        return Err((StatusCode::NOT_FOUND, "该收款方式没有收款码图片".into()));
    }
    let b64 = crypto::decrypt_string(&dek, &method.qr_image);
    let bytes = BASE64_STANDARD
        .decode(b64.as_bytes())
        .map_err(|_| err500("收款码图片数据损坏"))?;
    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&method.qr_mime)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}

pub(crate) async fn clear_deleted_account_defaults(
    state: &AppState,
    account_id: i64,
) -> HandlerResult<()> {
    let methods = aa_payment_method::Entity::find()
        .filter(aa_payment_method::Column::DefaultAccountId.eq(account_id))
        .all(&state.db)
        .await
        .map_err(err500)?;
    for method in methods {
        let mut active: aa_payment_method::ActiveModel = method.into();
        active.default_account_id = Set(None);
        active.update(&state.db).await.map_err(err500)?;
    }
    Ok(())
}
