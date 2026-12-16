pub mod account_statements;
pub mod accounts;
pub mod auth;
pub mod bills;
pub mod budgets;
pub mod categories;
pub mod currencies;
pub mod dashboard;
pub mod debt_requests;
pub mod debts;
pub mod developer;
pub mod federation;
pub(crate) mod fees;
pub mod finance;
pub mod funds;
pub mod installment_reconcile;
pub mod installments;
pub mod investments;
pub mod passkeys;
pub mod refunds;
pub mod repayments;
pub mod savings;
pub mod settings;
pub mod shares;
pub mod sms_templates;
pub mod statistics;
pub mod subscriptions;
pub mod transfers;

use askama::Template;
use axum::{
    body::{to_bytes, Body},
    extract::{Path, Request},
    http::{header, HeaderValue, StatusCode},
    middleware::Next,
    response::{Html, IntoResponse, Response},
    Json,
};
use chrono::{Duration, NaiveDate, NaiveDateTime, Utc};
use sea_orm::{ConnectionTrait, EntityTrait};
use serde::Serialize;

pub(crate) const DEFAULT_ENTRY_TIME_LOCK_DAYS: i32 = 14;
pub(crate) const MAX_ENTRY_TIME_LOCK_DAYS: i32 = 36_500;

/// Business records cannot predate 1970 or use a future timestamp.
pub(crate) fn validate_occurred_at(value: NaiveDateTime) -> Result<(), (StatusCode, String)> {
    let minimum = NaiveDate::from_ymd_opt(1970, 1, 1)
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .expect("固定最小时间有效");
    if value < minimum {
        return Err((
            StatusCode::BAD_REQUEST,
            "时间不能早于 1970 年 1 月 1 日".into(),
        ));
    }
    if value > Utc::now().naive_utc() {
        return Err((
            StatusCode::BAD_REQUEST,
            "不能记录未来时间；请等待实际发生后再添加".into(),
        ));
    }
    Ok(())
}

pub(crate) async fn entry_time_lock_days<C: ConnectionTrait>(
    db: &C,
) -> Result<i32, (StatusCode, String)> {
    let days = crate::entity::preference::Entity::find_by_id(1)
        .one(db)
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
        .map(|pref| pref.entry_time_lock_days)
        .unwrap_or(DEFAULT_ENTRY_TIME_LOCK_DAYS);
    Ok(days.clamp(0, MAX_ENTRY_TIME_LOCK_DAYS))
}

pub(crate) fn validate_occurred_at_with_lock(
    value: NaiveDateTime,
    lock_days: i32,
) -> Result<(), (StatusCode, String)> {
    validate_occurred_at(value)?;
    if lock_days > 0 {
        let earliest = Utc::now().naive_utc() - Duration::days(i64::from(lock_days));
        if value < earliest {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "时间不能早于当前时间前 {lock_days} 天（防误填锁定，可在设置中调整）"
                ),
            ));
        }
    }
    Ok(())
}

pub(crate) async fn validate_entry_time_lock<C: ConnectionTrait>(
    db: &C,
    value: NaiveDateTime,
) -> Result<(), (StatusCode, String)> {
    let lock_days = entry_time_lock_days(db).await?;
    validate_occurred_at_with_lock(value, lock_days)
}

/// 无时区数据库时间始终按 UTC 解释；仅查询和自然日聚合转换访问者的 IANA 时区。
#[derive(Clone, Copy)]
pub struct ClientTimeZone(pub chrono_tz::Tz);

impl ClientTimeZone {
    pub fn today(self) -> chrono::NaiveDate {
        chrono::Utc::now().with_timezone(&self.0).date_naive()
    }

    pub fn local_datetime(self, utc: chrono::NaiveDateTime) -> chrono::DateTime<chrono_tz::Tz> {
        utc.and_utc().with_timezone(&self.0)
    }

    pub fn date(self, utc: chrono::NaiveDateTime) -> chrono::NaiveDate {
        self.local_datetime(utc).date_naive()
    }

    pub fn from_query(self, value: &str) -> Result<Self, (StatusCode, String)> {
        if value.trim().is_empty() {
            return Ok(self);
        }
        value.trim().parse().map(Self).map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                "时区无效，请使用 IANA 时区名称".into(),
            )
        })
    }
}

pub(crate) fn parse_search_date(
    value: &str,
    label: &str,
) -> Result<Option<chrono::NaiveDate>, (StatusCode, String)> {
    if value.trim().is_empty() {
        return Ok(None);
    }
    chrono::NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d")
        .map(Some)
        .map_err(|_| (StatusCode::BAD_REQUEST, format!("{label}格式不正确")))
}

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorTemplate {
    status: u16,
    title: String,
    message: String,
}

#[derive(Serialize)]
struct ErrorPayload {
    ok: bool,
    status: u16,
    error: String,
}

fn error_message(content_type: &str, body: &[u8], status: StatusCode) -> String {
    let raw = String::from_utf8_lossy(body).trim().to_string();
    if content_type.contains("application/json") {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
            for key in ["error", "message", "detail"] {
                if let Some(message) = value.get(key).and_then(|item| item.as_str()) {
                    if !message.trim().is_empty() {
                        return message.trim().to_string();
                    }
                }
            }
        }
    }
    if !raw.is_empty() {
        return raw;
    }
    status
        .canonical_reason()
        .map(|reason| format!("请求失败：{reason}"))
        .unwrap_or_else(|| "请求处理失败".to_string())
}

/// 把所有失败响应统一转换成可消费的错误协议：短信接口/脚本/htmx 请求返回 JSON，
/// 普通浏览器导航返回完整 HTML 错误页。原始错误详情不会被吞掉。
pub async fn render_error_response(request: Request, next: Next) -> Response {
    let is_sms_webhook = request.uri().path() == "/api/sms";
    let accepts_json = request
        .headers()
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("application/json"));
    let sends_json = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("application/json"));
    let is_htmx = request
        .headers()
        .get("hx-request")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("true"));
    let is_public_share =
        request.uri().path().starts_with("/s/") || request.uri().path().starts_with("/r/");
    let response = next.run(request).await;
    let status = response.status();
    if !status.is_client_error() && !status.is_server_error() {
        return response;
    }

    let (mut parts, body) = response.into_parts();
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let message = match to_bytes(body, usize::MAX).await {
        Ok(body) => error_message(content_type, &body, status),
        Err(error) => format!(
            "请求失败（HTTP {}），读取原始错误详情失败：{error}",
            status.as_u16()
        ),
    };
    if status.is_server_error() {
        crate::dev_log::error(format!("请求处理失败（{}）: {message}", status.as_u16()));
    }

    let rendered = if is_sms_webhook || accepts_json || sends_json || is_htmx {
        Json(ErrorPayload {
            ok: false,
            status: status.as_u16(),
            error: message,
        })
        .into_response()
    } else {
        let title = if status.is_server_error() {
            "服务器处理失败"
        } else if status == StatusCode::NOT_FOUND {
            "没有找到请求的内容"
        } else {
            "操作失败"
        };
        let html = ErrorTemplate {
            status: status.as_u16(),
            title: title.to_string(),
            message,
        }
        .render()
        .unwrap_or_else(|error| format!("请求失败，且错误页面渲染失败：{error}"));
        Html(html).into_response()
    };
    let (rendered_parts, body) = rendered.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.remove(header::CONTENT_ENCODING);
    parts.headers.remove(header::ETAG);
    parts.headers.extend(rendered_parts.headers);
    parts
        .headers
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if is_public_share {
        parts.headers.insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        );
        parts.headers.insert(
            "x-robots-tag",
            HeaderValue::from_static("noindex, nofollow, noarchive"),
        );
        parts.headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'none'; style-src 'self'; script-src 'unsafe-inline'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
            ),
        );
        parts.headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
    }
    Response::from_parts(parts, body)
}

pub(crate) fn stylesheet_version() -> u64 {
    use std::hash::{DefaultHasher, Hasher};

    static VERSION: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
        let mut hasher = DefaultHasher::new();
        hasher.write(include_bytes!("../../static/app.css"));
        hasher.finish()
    });
    *VERSION
}

pub async fn stylesheet() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        include_str!("../../static/app.css"),
    )
}

pub async fn browser_asset(Path(path): Path<String>) -> Response {
    let (content_type, body): (&str, &'static [u8]) = match path.as_str() {
        "receipt-scanner.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../static/receipt-scanner.js"),
        ),
        "vendor/htmx.min.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../static/vendor/htmx.min.js"),
        ),
        "vendor/chart.umd.min.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../static/vendor/chart.umd.min.js"),
        ),
        "ocr/tesseract.min.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../static/ocr/tesseract.min.js"),
        ),
        "ocr/worker.min.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../static/ocr/worker.min.js"),
        ),
        "ocr/tesseract-core-lstm.wasm.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../static/ocr/tesseract-core-lstm.wasm.js"),
        ),
        "ocr/tesseract-core-simd-lstm.wasm.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../static/ocr/tesseract-core-simd-lstm.wasm.js"),
        ),
        "ocr/tesseract-core-relaxedsimd-lstm.wasm.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("../../static/ocr/tesseract-core-relaxedsimd-lstm.wasm.js"),
        ),
        "ocr/chi_sim.traineddata.gz" => (
            "application/gzip",
            include_bytes!("../../static/ocr/chi_sim.traineddata.gz"),
        ),
        "ocr/eng.traineddata.gz" => (
            "application/gzip",
            include_bytes!("../../static/ocr/eng.traineddata.gz"),
        ),
        _ => return (StatusCode::NOT_FOUND, "静态资源不存在").into_response(),
    };
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        Body::from(body),
    )
        .into_response()
}

pub async fn service_worker() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
            (
                header::HeaderName::from_static("service-worker-allowed"),
                "/",
            ),
        ],
        include_str!("../../static/service-worker.js"),
    )
}

pub struct Pagination {
    pub page: usize,
    pub per_page: usize,
    pub total_pages: usize,
    pub start: usize,
}

pub struct PageLink {
    pub page: usize,
    pub is_gap: bool,
    pub is_current: bool,
}

pub struct PaginationParam {
    pub name: String,
    pub value: String,
}

pub struct PaginationView {
    pub action: String,
    pub page: usize,
    pub per_page: usize,
    pub total_pages: usize,
    pub total_records: usize,
    pub unit: String,
    pub links: Vec<PageLink>,
    pub params: Vec<PaginationParam>,
}

pub fn pagination(
    total_records: usize,
    requested_page: usize,
    requested_per_page: usize,
) -> Pagination {
    let per_page = match requested_per_page {
        100 => 100,
        200 => 200,
        _ => 50,
    };
    let total_pages = total_records.max(1).div_ceil(per_page);
    let page = requested_page.max(1).min(total_pages);
    Pagination {
        page,
        per_page,
        total_pages,
        start: (page - 1) * per_page,
    }
}

pub fn pagination_view<I, K, V>(
    pagination: &Pagination,
    total_records: usize,
    action: &str,
    unit: &str,
    params: I,
) -> PaginationView
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<String>,
    V: Into<String>,
{
    let mut pages = vec![1usize];
    for candidate in 2..=3.min(pagination.total_pages) {
        pages.push(candidate);
    }
    let window_start = pagination.page.saturating_sub(2).max(1);
    let window_end = pagination
        .page
        .saturating_add(2)
        .min(pagination.total_pages);
    for candidate in window_start..=window_end {
        pages.push(candidate);
    }
    pages.push(pagination.total_pages);
    pages.sort_unstable();
    pages.dedup();

    let mut links = Vec::new();
    let mut previous = 0usize;
    for page in pages {
        if previous > 0 && page > previous + 1 {
            links.push(PageLink {
                page: 0,
                is_gap: true,
                is_current: false,
            });
        }
        links.push(PageLink {
            page,
            is_gap: false,
            is_current: page == pagination.page,
        });
        previous = page;
    }

    PaginationView {
        action: action.into(),
        page: pagination.page,
        per_page: pagination.per_page,
        total_pages: pagination.total_pages,
        total_records,
        unit: unit.into(),
        links,
        params: params
            .into_iter()
            .map(|(name, value)| PaginationParam {
                name: name.into(),
                value: value.into(),
            })
            .collect(),
    }
}

/// 将分格式化为 "12.34" 形式的字符串
pub fn fmt_cents(cents: i64) -> String {
    rust_decimal::Decimal::new(cents, 2).to_string()
}

pub fn transfer_to_cents(
    dek: &crate::crypto::Dek,
    transfer: &crate::entity::transfer::Model,
) -> i64 {
    if transfer.to_amount.is_empty() {
        crate::crypto::decrypt_cents(dek, &transfer.amount)
    } else {
        crate::crypto::decrypt_cents(dek, &transfer.to_amount)
    }
}

pub fn mask_card_number(value: &str) -> String {
    let start = value
        .char_indices()
        .rev()
        .nth(3)
        .map_or(0, |(index, _)| index);
    value[start..].to_owned()
}

pub fn mask_account_username(value: &str) -> String {
    // A short username must not be revealed in full, even when it has only one character.
    let length = value.chars().count();
    match length {
        0 => String::new(),
        1 => "隐藏".into(),
        _ => value.chars().skip(length - 4.min(length - 1)).collect(),
    }
}

#[cfg(test)]
mod identity_privacy_tests {
    #[test]
    fn short_usernames_do_not_reveal_the_full_value() {
        for value in ["甲", "甲乙", "甲乙丙", "甲乙丙丁", "1", "11", "111", "1111"] {
            let suffix = super::mask_account_username(value);
            assert_ne!(suffix, value);
            if value.chars().count() > 1 {
                assert!(value.ends_with(&suffix));
                assert!(suffix.chars().count() < value.chars().count());
            }
        }
    }

    #[test]
    fn entry_time_lock_rejects_older_dates_and_allows_zero_disable() {
        let now = chrono::Utc::now().naive_utc();
        let thirteen_days_ago = now - chrono::Duration::days(13);
        let fifteen_days_ago = now - chrono::Duration::days(15);
        assert!(super::validate_occurred_at_with_lock(thirteen_days_ago, 14).is_ok());
        assert!(super::validate_occurred_at_with_lock(fifteen_days_ago, 14).is_err());
        assert!(super::validate_occurred_at_with_lock(fifteen_days_ago, 30).is_ok());
        assert!(super::validate_occurred_at_with_lock(fifteen_days_ago, 0).is_ok());
    }
}
