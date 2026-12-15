use askama::Template;
use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::{Html, Redirect},
    Form, Json,
};
use chrono::{Duration, Months, NaiveDateTime};
use rust_decimal::{prelude::ToPrimitive, Decimal};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder, Set,
    TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    str::FromStr,
};

use crate::{
    crypto, currency,
    entity::{account, account_detail, bill, category, subscription},
    AppState, SessionDek,
};

type HandlerResult<T> = Result<T, (StatusCode, String)>;
const TIME_FMT: &str = "%Y-%m-%dT%H:%M";

fn err500(e: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn bad_request(msg: &str) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, msg.to_string())
}

struct AccountOption {
    id: i64,
    name: String,
    currency: String,
}

struct CategoryOption {
    name: String,
}

struct SubscriptionRow {
    id: i64,
    name: String,
    amount: String,
    annual_amount: String,
    annual_cents: i64,
    category: String,
    period_label: String,
    expires_at: String,
    resume_default_expires: String,
    note: String,
    expired: bool,
    due_soon: bool,
    paused: bool,
    status: String,
    period: String,
    currency: String,
    expires_at_value: NaiveDateTime,
    auto_debit: bool,
    auto_debit_account_id: i64,
    auto_debit_label: String,
}

#[derive(Template)]
#[template(path = "subscriptions.html")]
struct SubscriptionsTemplate {
    page_heading: String,
    advanced_search: bool,
    search_action: String,
    subscriptions: Vec<SubscriptionRow>,
    annual_estimates: Vec<String>,
    accounts: Vec<AccountOption>,
    total_count: usize,
    due_soon_count: usize,
    expired_count: usize,
    mode: String,
    keyword: String,
    status: String,
    period: String,
    currency: String,
    category: String,
    start_date: String,
    end_date: String,
    has_filters: bool,
    categories: Vec<CategoryOption>,
    currencies: &'static [currency::CurrencyOption],
    per_page: usize,
    pagination: super::PaginationView,
}

#[derive(Template)]
#[template(path = "subscription_form.html")]
struct SubscriptionFormTemplate {
    heading: String,
    action: String,
    categories: Vec<CategoryOption>,
    name: String,
    amount: String,
    currency: String,
    currencies: &'static [currency::CurrencyOption],
    category: String,
    period: String,
    expires_at: String,
    note: String,
    accounts: Vec<AccountOption>,
    auto_debit: bool,
    auto_debit_account_id: i64,
    balance_check_days: i32,
}

#[derive(Deserialize)]
pub struct SubscriptionFormData {
    name: String,
    amount: String,
    currency: String,
    category: String,
    period: String,
    expires_at: String,
    note: String,
    #[serde(default)]
    auto_debit: bool,
    #[serde(default)]
    auto_debit_account_id: i64,
    #[serde(default)]
    balance_check_days: String,
}

#[derive(Deserialize)]
pub struct CreateExpenseFormData {
    account_id: i64,
}

#[derive(Deserialize)]
pub struct ResumeSubscriptionFormData {
    mode: String,
    #[serde(default)]
    account_id: i64,
    #[serde(default)]
    expires_at: String,
}

#[derive(Default, Deserialize)]
pub struct SubscriptionsQuery {
    #[serde(default)]
    page: usize,
    #[serde(default)]
    per_page: usize,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    keyword: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    period: String,
    #[serde(default)]
    currency: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    start_date: String,
    #[serde(default)]
    end_date: String,
}

struct ParsedSubscription {
    name: String,
    amount: i64,
    currency: String,
    category: String,
    period: String,
    expires_at: NaiveDateTime,
    note: String,
    auto_debit_account_id: Option<i64>,
    balance_check_days: i32,
}

#[derive(Serialize)]
pub struct RunDueResponse {
    ok: bool,
    executed: usize,
    failures: Vec<String>,
    message: String,
}

fn parse_form(form: SubscriptionFormData) -> HandlerResult<ParsedSubscription> {
    let name = form.name.trim();
    if name.is_empty() {
        return Err(bad_request("订阅服务名不能为空"));
    }
    let amount_decimal = Decimal::from_str(form.amount.trim())
        .map_err(|_| bad_request("金额格式不正确"))?
        .round_dp(2);
    if amount_decimal <= Decimal::ZERO {
        return Err(bad_request("金额必须大于 0"));
    }
    let amount = (amount_decimal * Decimal::from(100))
        .to_i64()
        .ok_or_else(|| bad_request("金额超出范围"))?;
    if !currency::valid(&form.currency) {
        return Err(bad_request("订阅货币无效"));
    }
    let category = form.category.trim();
    if category.is_empty() {
        return Err(bad_request("支出分类不能为空"));
    }
    if !valid_period(&form.period) {
        return Err(bad_request("订阅周期无效"));
    }
    let expires_at = NaiveDateTime::parse_from_str(form.expires_at.trim(), TIME_FMT)
        .map_err(|_| bad_request("到期时间格式不正确"))?;
    let balance_check_days = if form.balance_check_days.trim().is_empty() {
        3
    } else {
        form.balance_check_days
            .trim()
            .parse::<i32>()
            .map_err(|_| bad_request("余额检查提前天数格式不正确"))?
    };
    if !(0..=30).contains(&balance_check_days) {
        return Err(bad_request("余额检查只能提前 0 到 30 天"));
    }
    let auto_debit_account_id = if form.auto_debit {
        if form.auto_debit_account_id <= 0 {
            return Err(bad_request("启用自动扣款时必须选择扣款账户"));
        }
        Some(form.auto_debit_account_id)
    } else {
        None
    };
    Ok(ParsedSubscription {
        name: name.into(),
        amount,
        currency: form.currency,
        category: category.into(),
        period: form.period,
        expires_at,
        note: form.note.trim().into(),
        auto_debit_account_id,
        balance_check_days,
    })
}

fn valid_period(period: &str) -> bool {
    matches!(period, "day" | "week" | "month" | "quarter" | "year")
}

pub(crate) fn period_label(period: &str) -> &'static str {
    match period {
        "day" => "每日",
        "week" => "每周",
        "month" => "每月",
        "quarter" => "每季",
        "year" => "每年",
        _ => "未知周期",
    }
}

pub(crate) fn annual_estimate_cents(amount: i64, period: &str) -> HandlerResult<i64> {
    if amount < 0 {
        return Err(bad_request("订阅金额不能为负数"));
    }
    let (multiplier, divisor) = match period {
        "day" => (365, 1),
        "week" => (365, 7),
        "month" => (12, 1),
        "quarter" => (4, 1),
        "year" => (1, 1),
        _ => return Err(bad_request("订阅周期无效，无法估算全年费用")),
    };
    let annual = i128::from(amount)
        .checked_mul(multiplier)
        .and_then(|value| value.checked_add(divisor / 2))
        .map(|value| value / divisor)
        .and_then(|value| i64::try_from(value).ok())
        .ok_or_else(|| bad_request("订阅全年费用估算超出金额范围"))?;
    Ok(annual)
}

fn renewed_expiry(
    expires_at: NaiveDateTime,
    period: &str,
    now: NaiveDateTime,
) -> HandlerResult<NaiveDateTime> {
    let base = expires_at.max(now);
    let renewed = match period {
        "day" => base.checked_add_signed(Duration::days(1)),
        "week" => base.checked_add_signed(Duration::weeks(1)),
        "month" => base.checked_add_months(Months::new(1)),
        "quarter" => base.checked_add_months(Months::new(3)),
        "year" => base.checked_add_months(Months::new(12)),
        _ => return Err(bad_request("订阅周期无效")),
    };
    renewed.ok_or_else(|| bad_request("续期后的到期时间超出范围"))
}

async fn expense_categories(
    state: &AppState,
    dek: &crypto::Dek,
) -> HandlerResult<Vec<CategoryOption>> {
    Ok(category::Entity::find()
        .order_by_asc(category::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .filter(|category| category.kind == "expense")
        .map(|category| CategoryOption {
            name: crypto::decrypt_string(dek, &category.name),
        })
        .collect())
}

async fn account_options(state: &AppState, dek: &crypto::Dek) -> HandlerResult<Vec<AccountOption>> {
    let details: HashMap<i64, account_detail::Model> = account_detail::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|detail| (detail.account_id, detail))
        .collect();
    let accounts = account::Entity::find()
        .order_by_asc(account::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let mut names = super::bills::account_display_names(dek, &accounts, &details);
    Ok(accounts
        .into_iter()
        .filter(crate::investment_funds::is_money_account)
        .map(|account| AccountOption {
            id: account.id,
            name: names.remove(&account.id).unwrap_or_default(),
            currency: account.currency,
        })
        .collect())
}

async fn validate_auto_debit_account(
    state: &AppState,
    account_id: Option<i64>,
    subscription_currency: &str,
) -> HandlerResult<()> {
    let Some(account_id) = account_id else {
        return Ok(());
    };
    let account = account::Entity::find_by_id(account_id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("自动扣款账户不存在"))?;
    crate::investment_funds::validate_money_account(state, &account).await?;
    if account.currency != subscription_currency {
        return Err(bad_request("自动扣款账户必须与订阅使用相同货币"));
    }
    Ok(())
}

pub async fn list(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(time_zone): Extension<super::ClientTimeZone>,
    Query(query): Query<SubscriptionsQuery>,
) -> HandlerResult<Html<String>> {
    render_list(&state, &dek, query, false, time_zone).await
}

pub async fn advanced_search(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(time_zone): Extension<super::ClientTimeZone>,
    Query(query): Query<SubscriptionsQuery>,
) -> HandlerResult<Html<String>> {
    render_list(&state, &dek, query, true, time_zone).await
}

async fn render_list(
    state: &AppState,
    dek: &crypto::Dek,
    mut query: SubscriptionsQuery,
    advanced_search: bool,
    time_zone: super::ClientTimeZone,
) -> HandlerResult<Html<String>> {
    if !advanced_search {
        query.mode = "and".into();
        query.status.clear();
        query.period.clear();
        query.currency.clear();
        query.category.clear();
        query.start_date.clear();
        query.end_date.clear();
    }
    let start_date = super::parse_search_date(&query.start_date, "开始日期")?;
    let end_date = super::parse_search_date(&query.end_date, "结束日期")?;
    if start_date
        .zip(end_date)
        .is_some_and(|(start, end)| start > end)
    {
        return Err(bad_request("开始日期不能晚于结束日期"));
    }
    if !query.status.is_empty()
        && !matches!(
            query.status.as_str(),
            "active" | "due_soon" | "expired" | "paused"
        )
    {
        query.status.clear();
    }
    if !query.period.is_empty() && !valid_period(&query.period) {
        query.period.clear();
    }
    if !query.currency.is_empty() && !currency::valid(&query.currency) {
        query.currency.clear();
    }
    let now = chrono::Utc::now().naive_utc();
    let soon = now + Duration::days(7);
    let keyword = query.keyword.trim().to_lowercase();
    let category_filter = query.category.trim().to_lowercase();
    let mode_or = query.mode == "or";
    let has_filters = !keyword.is_empty()
        || !query.status.is_empty()
        || !query.period.is_empty()
        || !query.currency.is_empty()
        || !category_filter.is_empty()
        || start_date.is_some()
        || end_date.is_some();
    let accounts = account_options(state, dek).await?;
    let account_names = accounts
        .iter()
        .map(|account| (account.id, account.name.clone()))
        .collect::<HashMap<_, _>>();
    let subscriptions = subscription::Entity::find()
        .order_by_asc(subscription::Column::ExpiresAt)
        .order_by_asc(subscription::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|subscription| {
            let paused = subscription.paused;
            let expired = !paused && subscription.expires_at < now;
            let due_soon = !paused && !expired && subscription.expires_at <= soon;
            let status = if paused {
                "已暂停"
            } else if expired {
                "已到期"
            } else if due_soon {
                "7 天内到期"
            } else {
                "有效"
            };
            let category = crypto::decrypt_string(dek, &subscription.category);
            let amount = crypto::decrypt_cents(dek, &subscription.amount);
            let annual_cents = annual_estimate_cents(amount, &subscription.period)?;
            let resume_default = if paused && subscription.expires_at <= now {
                renewed_expiry(subscription.expires_at, &subscription.period, now)?
            } else {
                subscription.expires_at
            };
            Ok(SubscriptionRow {
                id: subscription.id,
                name: crypto::decrypt_string(dek, &subscription.name),
                amount: currency::format(amount, &subscription.currency),
                annual_amount: currency::format(annual_cents, &subscription.currency),
                annual_cents,
                category,
                period_label: period_label(&subscription.period).into(),
                expires_at: subscription.expires_at.format(TIME_FMT).to_string(),
                resume_default_expires: resume_default.format(TIME_FMT).to_string(),
                note: crypto::decrypt_string(dek, &subscription.note),
                expired,
                due_soon,
                paused,
                status: status.into(),
                period: subscription.period,
                currency: subscription.currency,
                expires_at_value: subscription.expires_at,
                auto_debit: subscription.auto_debit_account_id.is_some(),
                auto_debit_account_id: subscription.auto_debit_account_id.unwrap_or_default(),
                auto_debit_label: subscription
                    .auto_debit_account_id
                    .and_then(|id| account_names.get(&id))
                    .map(|name| {
                        format!(
                            "自动扣款 · {name} · 提前 {} 天检查",
                            subscription.balance_check_days
                        )
                    })
                    .unwrap_or_default(),
            })
        })
        .collect::<HandlerResult<Vec<_>>>()?
        .into_iter()
        .filter(|row| {
            let mut conditions = Vec::new();
            if !keyword.is_empty() {
                conditions.push(
                    format!(
                        "{} {} {} {} {} {}",
                        row.name,
                        row.category,
                        row.note,
                        row.period_label,
                        row.currency,
                        row.status
                    )
                    .to_lowercase()
                    .contains(&keyword),
                );
            }
            if !query.status.is_empty() {
                conditions.push(match query.status.as_str() {
                    "expired" => row.expired,
                    "due_soon" => row.due_soon,
                    "paused" => row.paused,
                    "active" => !row.paused && !row.expired && !row.due_soon,
                    _ => true,
                });
            }
            if !query.period.is_empty() {
                conditions.push(row.period == query.period);
            }
            if !query.currency.is_empty() {
                conditions.push(row.currency == query.currency);
            }
            if !category_filter.is_empty() {
                conditions.push(row.category.to_lowercase() == category_filter);
            }
            if start_date.is_some() || end_date.is_some() {
                let date = time_zone.date(row.expires_at_value);
                conditions.push(
                    start_date.is_none_or(|start| date >= start)
                        && end_date.is_none_or(|end| date <= end),
                );
            }
            if conditions.is_empty() {
                true
            } else if mode_or {
                conditions.into_iter().any(|matched| matched)
            } else {
                conditions.into_iter().all(|matched| matched)
            }
        })
        .collect::<Vec<_>>();
    let total_records = subscriptions.len();
    let expired_count = subscriptions.iter().filter(|row| row.expired).count();
    let due_soon_count = subscriptions.iter().filter(|row| row.due_soon).count();
    let mut annual_totals = BTreeMap::<String, i64>::new();
    for row in &subscriptions {
        let total = annual_totals.entry(row.currency.clone()).or_default();
        *total = total.checked_add(row.annual_cents).ok_or_else(|| {
            bad_request(&format!(
                "{} 订阅全年费用估算汇总超出金额范围",
                row.currency
            ))
        })?;
    }
    let annual_estimates = annual_totals
        .into_iter()
        .map(|(currency, cents)| currency::format(cents, &currency))
        .collect();
    let pagination = super::pagination(total_records, query.page, query.per_page);
    let subscriptions = subscriptions
        .into_iter()
        .skip(pagination.start)
        .take(pagination.per_page)
        .collect();
    let html = SubscriptionsTemplate {
        page_heading: if advanced_search {
            "订阅高级搜索"
        } else {
            "订阅服务"
        }
        .into(),
        advanced_search,
        search_action: if advanced_search {
            "/subscriptions/search"
        } else {
            "/subscriptions"
        }
        .into(),
        total_count: total_records,
        subscriptions,
        annual_estimates,
        accounts,
        due_soon_count,
        expired_count,
        mode: if mode_or { "or" } else { "and" }.into(),
        keyword: query.keyword.clone(),
        status: query.status.clone(),
        period: query.period.clone(),
        currency: query.currency.clone(),
        category: query.category.clone(),
        start_date: query.start_date.clone(),
        end_date: query.end_date.clone(),
        has_filters,
        categories: expense_categories(state, dek).await?,
        currencies: currency::CURRENCIES,
        per_page: pagination.per_page,
        pagination: super::pagination_view(
            &pagination,
            total_records,
            if advanced_search {
                "/subscriptions/search"
            } else {
                "/subscriptions"
            },
            "个订阅",
            [
                ("mode", query.mode.clone()),
                ("keyword", query.keyword.clone()),
                ("status", query.status.clone()),
                ("period", query.period.clone()),
                ("currency", query.currency.clone()),
                ("category", query.category.clone()),
                ("start_date", query.start_date.clone()),
                ("end_date", query.end_date.clone()),
            ],
        ),
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn new_form(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
) -> HandlerResult<Html<String>> {
    let html = SubscriptionFormTemplate {
        heading: "新增订阅".into(),
        action: "/subscriptions".into(),
        categories: expense_categories(&state, &dek).await?,
        name: String::new(),
        amount: String::new(),
        currency: currency::default_currency(&state).await.map_err(err500)?,
        currencies: currency::CURRENCIES,
        category: String::new(),
        period: "month".into(),
        expires_at: chrono::Utc::now().naive_utc().format(TIME_FMT).to_string(),
        note: String::new(),
        accounts: account_options(&state, &dek).await?,
        auto_debit: false,
        auto_debit_account_id: 0,
        balance_check_days: 3,
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn create(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Form(form): Form<SubscriptionFormData>,
) -> HandlerResult<Redirect> {
    let parsed = parse_form(form)?;
    super::bills::selected_category(&state, &dek, "expense", &parsed.category).await?;
    validate_auto_debit_account(&state, parsed.auto_debit_account_id, &parsed.currency).await?;
    subscription::ActiveModel {
        name: Set(crypto::encrypt(&dek, parsed.name.as_bytes())),
        amount: Set(crypto::encrypt_cents(&dek, parsed.amount)),
        currency: Set(parsed.currency),
        category: Set(crypto::encrypt(&dek, parsed.category.as_bytes())),
        period: Set(parsed.period),
        expires_at: Set(parsed.expires_at),
        auto_debit_account_id: Set(parsed.auto_debit_account_id),
        balance_check_days: Set(parsed.balance_check_days),
        paused: Set(false),
        note: Set(crypto::encrypt(&dek, parsed.note.as_bytes())),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&state.db)
    .await
    .map_err(err500)?;
    Ok(Redirect::to("/subscriptions"))
}

pub async fn edit_form(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
) -> HandlerResult<Html<String>> {
    let subscription = subscription::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "订阅不存在".into()))?;
    let html = SubscriptionFormTemplate {
        heading: "编辑订阅".into(),
        action: format!("/subscriptions/{id}/edit"),
        categories: expense_categories(&state, &dek).await?,
        name: crypto::decrypt_string(&dek, &subscription.name),
        amount: super::fmt_cents(crypto::decrypt_cents(&dek, &subscription.amount)),
        currency: subscription.currency,
        currencies: currency::CURRENCIES,
        category: crypto::decrypt_string(&dek, &subscription.category),
        period: subscription.period,
        expires_at: subscription.expires_at.format(TIME_FMT).to_string(),
        note: crypto::decrypt_string(&dek, &subscription.note),
        accounts: account_options(&state, &dek).await?,
        auto_debit: subscription.auto_debit_account_id.is_some(),
        auto_debit_account_id: subscription.auto_debit_account_id.unwrap_or_default(),
        balance_check_days: subscription.balance_check_days,
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn update(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
    Form(form): Form<SubscriptionFormData>,
) -> HandlerResult<Redirect> {
    let parsed = parse_form(form)?;
    super::bills::selected_category(&state, &dek, "expense", &parsed.category).await?;
    validate_auto_debit_account(&state, parsed.auto_debit_account_id, &parsed.currency).await?;
    let subscription = subscription::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "订阅不存在".into()))?;
    let mut active = subscription.into_active_model();
    active.name = Set(crypto::encrypt(&dek, parsed.name.as_bytes()));
    active.amount = Set(crypto::encrypt_cents(&dek, parsed.amount));
    active.currency = Set(parsed.currency);
    active.category = Set(crypto::encrypt(&dek, parsed.category.as_bytes()));
    active.period = Set(parsed.period);
    active.expires_at = Set(parsed.expires_at);
    active.auto_debit_account_id = Set(parsed.auto_debit_account_id);
    active.balance_check_days = Set(parsed.balance_check_days);
    active.note = Set(crypto::encrypt(&dek, parsed.note.as_bytes()));
    active.update(&state.db).await.map_err(err500)?;
    Ok(Redirect::to("/subscriptions"))
}

pub async fn pause(State(state): State<AppState>, Path(id): Path<i64>) -> HandlerResult<Redirect> {
    let _balance_guard = state.balance_writes.lock().await;
    let subscription = subscription::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "订阅不存在".into()))?;
    if !subscription.paused {
        let mut active = subscription.into_active_model();
        active.paused = Set(true);
        active.update(&state.db).await.map_err(err500)?;
    }
    Ok(Redirect::to("/subscriptions"))
}

pub async fn resume(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
    Form(form): Form<ResumeSubscriptionFormData>,
) -> HandlerResult<Redirect> {
    let _balance_guard = state.balance_writes.lock().await;
    let subscription = subscription::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "订阅不存在".into()))?;
    if !subscription.paused {
        return Err(bad_request("订阅未暂停，无需继续"));
    }
    match form.mode.as_str() {
        "charge_now" => {
            if form.account_id <= 0 {
                return Err(bad_request("请选择扣款账户"));
            }
            execute_expense(&state, &dek, subscription, form.account_id, false).await?;
        }
        "schedule" => {
            let expires_at = NaiveDateTime::parse_from_str(form.expires_at.trim(), TIME_FMT)
                .map_err(|_| bad_request("下次扣款时间格式不正确"))?;
            if expires_at <= chrono::Utc::now().naive_utc() {
                return Err(bad_request("下次扣款时间必须晚于现在"));
            }
            let mut active = subscription.into_active_model();
            active.paused = Set(false);
            active.expires_at = Set(expires_at);
            active.update(&state.db).await.map_err(err500)?;
        }
        _ => return Err(bad_request("继续方式无效")),
    }
    Ok(Redirect::to("/subscriptions"))
}

pub async fn create_expense(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Path(id): Path<i64>,
    Form(form): Form<CreateExpenseFormData>,
) -> HandlerResult<Redirect> {
    let _balance_guard = state.balance_writes.lock().await;
    let subscription = subscription::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "订阅不存在".into()))?;
    if subscription.paused {
        return Err(bad_request("订阅已暂停，请先继续订阅"));
    }
    execute_expense(&state, &dek, subscription, form.account_id, false).await?;
    Ok(Redirect::to("/subscriptions"))
}

async fn execute_expense(
    state: &AppState,
    dek: &crypto::Dek,
    subscription: subscription::Model,
    account_id: i64,
    automatic: bool,
) -> HandlerResult<()> {
    let subscription_amount = crypto::decrypt_cents(dek, &subscription.amount);
    let account = account::Entity::find_by_id(account_id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("付款账户不存在"))?;
    if automatic && account.currency != subscription.currency {
        return Err(bad_request("自动扣款账户与订阅货币不一致"));
    }
    let now = chrono::Utc::now().naive_utc();
    let amount = currency::convert_cents(
        state,
        subscription_amount,
        &subscription.currency,
        &account.currency,
        now.date(),
    )
    .await
    .map_err(err500)?;
    let category = crypto::decrypt_string(dek, &subscription.category);
    let selected_category =
        super::bills::selected_category(state, dek, "expense", &category).await?;
    super::accounts::ensure_balance_delta(
        state,
        dek,
        account_id,
        amount
            .checked_neg()
            .ok_or_else(|| bad_request("金额超出范围"))?,
    )
    .await?;
    let name = crypto::decrypt_string(dek, &subscription.name);
    let subscription_note = crypto::decrypt_string(dek, &subscription.note);
    let note = if subscription_note.is_empty() {
        if automatic {
            format!("自动扣款订阅：{name}")
        } else {
            format!("订阅：{name}")
        }
    } else {
        let prefix = if automatic {
            "自动扣款订阅"
        } else {
            "订阅"
        };
        format!("{prefix}：{name} · {subscription_note}")
    };
    let next_expiry = renewed_expiry(subscription.expires_at, &subscription.period, now)?;
    let transaction = state.db.begin().await.map_err(err500)?;
    bill::ActiveModel {
        account_id: Set(account_id),
        kind: Set("expense".into()),
        amount: Set(crypto::encrypt_cents(dek, amount)),
        category: Set(crypto::encrypt(dek, category.as_bytes())),
        category_id: Set(Some(selected_category.id)),
        is_food: Set(selected_category.is_food),
        note: Set(crypto::encrypt(dek, note.as_bytes())),
        happened_at: Set(now),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&transaction)
    .await
    .map_err(err500)?;
    let mut active = subscription.into_active_model();
    active.expires_at = Set(next_expiry);
    active.paused = Set(false);
    active.update(&transaction).await.map_err(err500)?;
    transaction.commit().await.map_err(err500)?;
    Ok(())
}

pub async fn run_due(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
) -> HandlerResult<Json<RunDueResponse>> {
    let _balance_guard = state.balance_writes.lock().await;
    let now = chrono::Utc::now().naive_utc();
    let due = subscription::Entity::find()
        .filter(subscription::Column::AutoDebitAccountId.is_not_null())
        .filter(subscription::Column::Paused.eq(false))
        .filter(subscription::Column::ExpiresAt.lte(now))
        .order_by_asc(subscription::Column::ExpiresAt)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let mut executed = 0usize;
    let mut failures = Vec::new();
    for item in due {
        let name = crypto::decrypt_string(&dek, &item.name);
        let Some(account_id) = item.auto_debit_account_id else {
            continue;
        };
        match execute_expense(&state, &dek, item, account_id, true).await {
            Ok(()) => executed += 1,
            Err((_, error)) => failures.push(format!("{name}：{error}")),
        }
    }
    let message = if executed == 0 && failures.is_empty() {
        "没有待执行的自动扣款".into()
    } else if failures.is_empty() {
        format!("已完成 {executed} 笔自动扣款")
    } else {
        format!("完成 {executed} 笔，{} 笔未执行", failures.len())
    };
    Ok(Json(RunDueResponse {
        ok: failures.is_empty(),
        executed,
        failures,
        message,
    }))
}

pub async fn delete(State(state): State<AppState>, Path(id): Path<i64>) -> HandlerResult<Redirect> {
    subscription::Entity::delete_by_id(id)
        .exec(&state.db)
        .await
        .map_err(err500)?;
    Ok(Redirect::to("/subscriptions"))
}

#[cfg(test)]
mod tests {
    use super::annual_estimate_cents;

    #[test]
    fn annual_estimates_follow_each_period() {
        for (period, expected) in [
            ("day", 3_650_000),
            ("week", 521_429),
            ("month", 120_000),
            ("quarter", 40_000),
            ("year", 10_000),
        ] {
            assert_eq!(annual_estimate_cents(10_000, period).unwrap(), expected);
        }
        assert_eq!(annual_estimate_cents(19_800, "year").unwrap(), 19_800);
        assert_eq!(annual_estimate_cents(0, "day").unwrap(), 0);
    }

    #[test]
    fn weekly_estimates_round_to_the_nearest_cent() {
        assert_eq!(annual_estimate_cents(1, "week").unwrap(), 52);
        assert_eq!(annual_estimate_cents(3, "week").unwrap(), 156);
        assert_eq!(annual_estimate_cents(4, "week").unwrap(), 209);
        assert_eq!(annual_estimate_cents(7, "week").unwrap(), 365);
    }

    #[test]
    fn annual_estimates_reject_invalid_or_overflowing_values() {
        assert!(annual_estimate_cents(-1, "month").is_err());
        assert!(annual_estimate_cents(100, "unknown").is_err());
        for period in ["day", "week", "month", "quarter"] {
            assert!(annual_estimate_cents(i64::MAX, period).is_err());
        }
        assert_eq!(annual_estimate_cents(i64::MAX, "year").unwrap(), i64::MAX);
        let monthly_limit = i64::MAX / 12;
        assert_eq!(
            annual_estimate_cents(monthly_limit, "month").unwrap(),
            monthly_limit * 12
        );
        assert!(annual_estimate_cents(monthly_limit + 1, "month").is_err());
    }
}
