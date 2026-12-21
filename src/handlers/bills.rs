use askama::Template;
use axum::{
    extract::{Extension, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    Form, Json,
};
use chrono::{Datelike, Duration, NaiveDateTime};
use rust_decimal::{prelude::ToPrimitive, Decimal};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder,
    QuerySelect, Set, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
};

use crate::{
    crypto, currency,
    entity::{
        account, account_detail, balance_adjustment, bill, bill_share, category, debt_person,
        debt_record, installment_item, installment_plan, investment_execution, savings_project,
        transfer,
    },
    AppState, SessionDek,
};

type HandlerResult<T> = Result<T, (StatusCode, String)>;

fn err500(e: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn bad_request(msg: &str) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, msg.to_string())
}

pub(crate) struct LedgerRow {
    pub(crate) happened_at: String,
    pub(crate) record_type: String,
    pub(crate) account_name: String,
    pub(crate) subject: String,
    pub(crate) note: String,
    pub(crate) amount: String,
    pub(crate) money_class: String,
    pub(crate) edit_url: String,
    pub(crate) share_url: String,
    pub(crate) refund_url: String,
    pub(crate) detail_url: String,
    pub(crate) delete_action: String,
    pub(crate) delete_confirm: String,
    pub(crate) sort_key: NaiveDateTime,
    pub(crate) bill_kind: String,
    pub(crate) amount_cents: i64,
    pub(crate) is_expense: bool,
}

#[derive(Default)]
struct PeriodSummary {
    month_income: i64,
    month_expense: i64,
    week_income: i64,
    week_expense: i64,
    day_income: i64,
    day_expense: i64,
    food_expense: i64,
}

#[derive(Clone)]
struct AccountOption {
    id: i64,
    name: String,
    kind: String,
    currency: String,
    transfer_fee_rate: String,
}

#[derive(Clone)]
struct CategoryOption {
    id: i64,
    kind: String,
    name: String,
}

#[derive(Template)]
#[template(path = "bills.html")]
struct BillsTemplate {
    page_heading: String,
    private_mode: bool,
    advanced_search: bool,
    search_action: String,
    export_action: String,
    records: Vec<LedgerRow>,
    month_income: String,
    month_expense: String,
    week_income: String,
    week_expense: String,
    day_income: String,
    day_expense: String,
    engel_coefficient: String,
    search_mode: String,
    start_date: String,
    end_date: String,
    flow_kind: String,
    category: String,
    min_income: String,
    max_income: String,
    min_expense: String,
    max_expense: String,
    keyword: String,
    has_filters: bool,
    search_categories: Vec<CategoryOption>,
    per_page: usize,
    total_records: usize,
    pagination: super::PaginationView,
    time_zone: String,
}

#[derive(Clone)]
struct SavingsQuickOption {
    id: i64,
    name: String,
    currency: String,
    account_name: String,
}

#[derive(Template)]
#[template(path = "quick_entry_page.html")]
struct QuickEntryPageTemplate {
    accounts: Vec<AccountOption>,
    quick_bill_accounts: Vec<AccountOption>,
    ordinary_accounts: Vec<AccountOption>,
    quick_transfer_from_accounts: Vec<AccountOption>,
    quick_transfer_to_accounts: Vec<AccountOption>,
    savings_projects: Vec<SavingsQuickOption>,
    transfer_source_accounts: Vec<AccountOption>,
    repayment_accounts: Vec<AccountOption>,
    quick_repayment_to_accounts: Vec<AccountOption>,
    quick_repayment_from_accounts: Vec<AccountOption>,
    categories: Vec<CategoryOption>,
    quick_expense_categories: Vec<CategoryOption>,
    quick_income_categories: Vec<CategoryOption>,
    happened_at: String,
    quick_entry_heading: String,
    quick_redirect_to: String,
    first_due_date: String,
    entry_time_lock_days: i32,
}

#[derive(Template)]
#[template(path = "bill_form.html")]
struct BillFormTemplate {
    heading: String,
    action: String,
    accounts: Vec<AccountOption>,
    categories: Vec<CategoryOption>,
    account_id: i64,
    kind: String,
    amount: String,
    category: String,
    note: String,
    happened_at: String,
    is_private: bool,
    metadata_only: bool,
    cancel_url: String,
}

#[derive(Deserialize)]
pub struct BillFormData {
    account_id: String,
    kind: String,
    amount: String,
    category: String,
    note: String,
    happened_at: String,
    #[serde(default)]
    is_private: bool,
    #[serde(default)]
    use_installment: bool,
    #[serde(default)]
    installment_term: String,
    #[serde(default)]
    installment_method: String,
    #[serde(default)]
    installment_annual_rate: String,
    #[serde(default)]
    installment_fee: String,
    #[serde(default)]
    installment_first_due_date: String,
    #[serde(default)]
    redirect_to: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillUpdateFormData {
    category: String,
    note: String,
    account_id: Option<String>,
    kind: Option<String>,
    amount: Option<String>,
    happened_at: Option<String>,
    is_private: Option<bool>,
}

#[derive(Deserialize)]
pub struct BatchBillEntryData {
    account_id: String,
    kind: String,
    amount: String,
    category: String,
    note: String,
    happened_at: String,
    #[serde(default)]
    is_private: bool,
}

#[derive(Deserialize)]
pub struct BatchBillFormData {
    entries: Vec<BatchBillEntryData>,
}

#[derive(Serialize)]
pub struct BillCreateResponse {
    ok: bool,
    message: String,
    redirect: String,
    count: usize,
}

#[derive(Deserialize)]
pub struct DeleteFormData {
    #[serde(default)]
    redirect_to: Option<String>,
}

#[derive(Default, Deserialize)]
pub struct BillsQuery {
    #[serde(default)]
    page: usize,
    #[serde(default)]
    per_page: usize,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    start_date: String,
    #[serde(default)]
    end_date: String,
    #[serde(default)]
    flow_kind: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    min_income: String,
    #[serde(default)]
    max_income: String,
    #[serde(default)]
    min_expense: String,
    #[serde(default)]
    max_expense: String,
    #[serde(default)]
    keyword: String,
    #[serde(default)]
    time_zone: String,
}

struct LedgerFilter {
    mode_or: bool,
    time_zone: super::ClientTimeZone,
    start_date: Option<chrono::NaiveDate>,
    end_date: Option<chrono::NaiveDate>,
    flow_kind: String,
    category: String,
    min_income: Option<i64>,
    max_income: Option<i64>,
    min_expense: Option<i64>,
    max_expense: Option<i64>,
    keyword: String,
}

fn ledger_redirect(redirect_to: Option<&str>) -> &'static str {
    match redirect_to {
        Some("/dashboard") => "/dashboard",
        Some("/bills/new") => "/bills/new",
        _ => "/bills",
    }
}

fn accepts_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("application/json"))
}

fn parse_search_amount(value: &str, label: &str) -> HandlerResult<Option<i64>> {
    if value.trim().is_empty() {
        return Ok(None);
    }
    let decimal = Decimal::from_str(value.trim())
        .map_err(|_| bad_request(&format!("{label}格式不正确")))?
        .round_dp(2);
    if decimal < Decimal::ZERO {
        return Err(bad_request(&format!("{label}不能小于 0")));
    }
    (decimal * Decimal::from(100))
        .to_i64()
        .map(Some)
        .ok_or_else(|| bad_request(&format!("{label}超出范围")))
}

impl LedgerFilter {
    fn from_query(query: &BillsQuery, time_zone: super::ClientTimeZone) -> HandlerResult<Self> {
        let start_date = super::parse_search_date(&query.start_date, "开始日期")?;
        let end_date = super::parse_search_date(&query.end_date, "结束日期")?;
        if start_date
            .zip(end_date)
            .is_some_and(|(start, end)| start > end)
        {
            return Err(bad_request("开始日期不能晚于结束日期"));
        }
        let flow_kind = match query.flow_kind.as_str() {
            "income" | "expense" => query.flow_kind.clone(),
            _ => String::new(),
        };
        let min_income = parse_search_amount(&query.min_income, "最低收入")?;
        let max_income = parse_search_amount(&query.max_income, "最高收入")?;
        if min_income
            .zip(max_income)
            .is_some_and(|(min, max)| min > max)
        {
            return Err(bad_request("最低收入不能大于最高收入"));
        }
        let min_expense = parse_search_amount(&query.min_expense, "最低支出")?;
        let max_expense = parse_search_amount(&query.max_expense, "最高支出")?;
        if min_expense
            .zip(max_expense)
            .is_some_and(|(min, max)| min > max)
        {
            return Err(bad_request("最低支出不能大于最高支出"));
        }
        Ok(Self {
            mode_or: query.mode == "or",
            time_zone,
            start_date,
            end_date,
            flow_kind,
            category: query.category.trim().to_string(),
            min_income,
            max_income,
            min_expense,
            max_expense,
            keyword: query.keyword.trim().to_lowercase(),
        })
    }

    fn is_active(&self) -> bool {
        self.start_date.is_some()
            || self.end_date.is_some()
            || !self.flow_kind.is_empty()
            || !self.category.is_empty()
            || self.min_income.is_some()
            || self.max_income.is_some()
            || self.min_expense.is_some()
            || self.max_expense.is_some()
            || !self.keyword.is_empty()
    }

    fn matches(&self, row: &LedgerRow) -> bool {
        let mut conditions = Vec::with_capacity(3);
        if self.start_date.is_some() || self.end_date.is_some() {
            let date = self.time_zone.date(row.sort_key);
            conditions.push(
                self.start_date.is_none_or(|start| date >= start)
                    && self.end_date.is_none_or(|end| date <= end),
            );
        }
        if !self.flow_kind.is_empty() {
            conditions.push(row.bill_kind == self.flow_kind);
        }
        if !self.category.is_empty() {
            conditions.push(!row.bill_kind.is_empty() && row.subject == self.category);
        }
        let income_range = self.min_income.is_some() || self.max_income.is_some();
        let expense_range = self.min_expense.is_some() || self.max_expense.is_some();
        if income_range || expense_range {
            let income_matches = income_range
                && row.bill_kind == "income"
                && self
                    .min_income
                    .is_none_or(|minimum| row.amount_cents >= minimum)
                && self
                    .max_income
                    .is_none_or(|maximum| row.amount_cents <= maximum);
            let expense_matches = expense_range
                && row.is_expense
                && self
                    .min_expense
                    .is_none_or(|minimum| row.amount_cents >= minimum)
                && self
                    .max_expense
                    .is_none_or(|maximum| row.amount_cents <= maximum);
            conditions.push(income_matches || expense_matches);
        }
        if !self.keyword.is_empty() {
            let haystack = format!(
                "{} {} {} {}",
                row.record_type, row.account_name, row.subject, row.note
            )
            .to_lowercase();
            conditions.push(haystack.contains(&self.keyword));
        }
        if conditions.is_empty() {
            true
        } else if self.mode_or {
            conditions.into_iter().any(|matches| matches)
        } else {
            conditions.into_iter().all(|matches| matches)
        }
    }
}

struct ParsedBill {
    account_id: i64,
    kind: String,
    amount: i64,
    category: String,
    note: String,
    happened_at: NaiveDateTime,
    is_private: bool,
    redirect_to: String,
    installment: Option<super::installments::NewPlan>,
}

fn signed_amount(kind: &str, amount: i64) -> HandlerResult<i64> {
    if kind == "income" {
        Ok(amount)
    } else {
        amount
            .checked_neg()
            .ok_or_else(|| bad_request("金额超出范围"))
    }
}

const TIME_FMT: &str = "%Y-%m-%dT%H:%M";

fn parse_form(form: BillFormData) -> HandlerResult<ParsedBill> {
    let account_id: i64 = form
        .account_id
        .parse()
        .map_err(|_| bad_request("账户无效"))?;
    if form.kind != "income" && form.kind != "expense" {
        return Err(bad_request("类型必须是收入或支出"));
    }
    let amount_dec = Decimal::from_str(form.amount.trim())
        .map_err(|_| bad_request("金额格式不正确"))?
        .round_dp(2);
    if amount_dec <= Decimal::ZERO {
        return Err(bad_request("金额必须大于 0"));
    }
    let amount = (amount_dec * Decimal::from(100))
        .to_i64()
        .ok_or_else(|| bad_request("金额超出范围"))?;
    if form.category.trim().is_empty() {
        return Err(bad_request("分类不能为空"));
    }
    let happened_at = NaiveDateTime::parse_from_str(form.happened_at.trim(), TIME_FMT)
        .map_err(|_| bad_request("时间格式不正确"))?;
    super::validate_occurred_at(happened_at)?;
    Ok(ParsedBill {
        account_id,
        kind: form.kind,
        amount,
        category: form.category.trim().to_string(),
        note: form.note.trim().to_string(),
        happened_at,
        is_private: form.is_private,
        redirect_to: ledger_redirect(form.redirect_to.as_deref()).into(),
        installment: if form.use_installment {
            Some(super::installments::parse_input(
                &form.installment_term,
                &form.installment_method,
                &form.installment_annual_rate,
                &form.installment_fee,
                &form.installment_first_due_date,
            )?)
        } else {
            None
        },
    })
}

async fn account_options(state: &AppState, dek: &crypto::Dek) -> HandlerResult<Vec<AccountOption>> {
    let accounts = account::Entity::find()
        .order_by_asc(account::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?;
    if accounts.is_empty() {
        return Err(bad_request("请先创建账户"));
    }
    let details: HashMap<i64, account_detail::Model> = account_detail::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|detail| (detail.account_id, detail))
        .collect();
    let mut names = account_display_names(dek, &accounts, &details);
    Ok(accounts
        .into_iter()
        .filter(crate::investment_funds::is_money_account)
        .map(|a| AccountOption {
            id: a.id,
            name: names.remove(&a.id).unwrap_or_default(),
            kind: a.kind,
            currency: a.currency,
            transfer_fee_rate: super::fees::format_rate(crypto::decrypt_cents(
                dek,
                &a.transfer_fee_rate_bps,
            )),
        })
        .collect())
}

pub(crate) fn account_display_name(
    dek: &crypto::Dek,
    account: &account::Model,
    detail: Option<&account_detail::Model>,
) -> String {
    let mut name = crypto::decrypt_string(dek, &account.name);
    append_account_identity(dek, detail, &mut name);
    name
}

pub(crate) fn account_display_names(
    dek: &crypto::Dek,
    accounts: &[account::Model],
    details: &HashMap<i64, account_detail::Model>,
) -> HashMap<i64, String> {
    let mut names: HashMap<_, _> = accounts
        .iter()
        .map(|account| {
            (
                account.id,
                account_display_name(dek, account, details.get(&account.id)),
            )
        })
        .collect();
    for account in accounts
        .iter()
        .filter(|account| account.parent_id.is_some())
    {
        if let Some(parent_name) = account.parent_id.and_then(|id| names.get(&id)) {
            if let Some(name) = names.get(&account.id) {
                let label = format!("{parent_name} / {name}");
                names.insert(account.id, label);
            }
        }
    }
    names
}

fn append_account_identity(
    dek: &crypto::Dek,
    detail: Option<&account_detail::Model>,
    name: &mut String,
) {
    if let Some(detail) = detail {
        let card_number = crypto::decrypt_string(dek, &detail.card_number);
        if !card_number.is_empty() {
            name.push('(');
            name.push_str(&super::mask_card_number(&card_number));
            name.push(')');
        } else {
            let username = crypto::decrypt_string(dek, &detail.account_username);
            if !username.is_empty() {
                name.push('(');
                name.push_str(&username);
                name.push(')');
            }
        }
    }
}

fn debt_kind_label(kind: &str) -> &'static str {
    match kind {
        "lend" => "借出",
        "borrow" => "借入",
        "repayment_received" => "收回还款",
        "repayment_paid" => "归还借款",
        _ => "借还",
    }
}

async fn ledger_rows(
    state: &AppState,
    dek: &crypto::Dek,
    time_zone: super::ClientTimeZone,
    private_mode: bool,
    mut period_summary: Option<&mut PeriodSummary>,
) -> HandlerResult<Vec<LedgerRow>> {
    let accounts = account::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?;
    let default_currency = currency::default_currency(state).await.map_err(err500)?;
    let today = time_zone.today();
    let currencies = accounts
        .iter()
        .map(|account| account.currency.clone())
        .collect::<Vec<_>>();
    let rates = currency::RateTable::load(state, currencies, &default_currency, today)
        .await
        .map_err(err500)?;
    let details: HashMap<i64, account_detail::Model> = account_detail::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|detail| (detail.account_id, detail))
        .collect();
    let account_names = account_display_names(dek, &accounts, &details);
    let account_currencies: HashMap<i64, String> = accounts
        .iter()
        .map(|account| (account.id, account.currency.clone()))
        .collect();
    let person_names: HashMap<i64, String> = debt_person::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|person| (person.id, crypto::decrypt_string(dek, &person.name)))
        .collect();
    let installment_plan_ids: HashMap<i64, i64> = installment_plan::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .filter_map(|plan| plan.bill_id.map(|bill_id| (bill_id, plan.id)))
        .collect();
    let transfers = transfer::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?;
    let transfer_fee_bill_ids: HashSet<i64> = transfers
        .iter()
        .filter_map(|transfer| transfer.fee_bill_id)
        .collect();
    let mut investment_transfer_ids = HashSet::new();
    let mut investment_fee_bill_ids = HashSet::new();
    for (transfer_id, fee_bill_id) in investment_execution::Entity::find()
        .select_only()
        .column(investment_execution::Column::TransferId)
        .column(investment_execution::Column::FeeBillId)
        .into_tuple::<(Option<i64>, Option<i64>)>()
        .all(&state.db)
        .await
        .map_err(err500)?
    {
        investment_transfer_ids.extend(transfer_id);
        investment_fee_bill_ids.extend(fee_bill_id);
    }
    let installment_fee_bill_ids: HashSet<i64> = installment_item::Entity::find()
        .select_only()
        .column(installment_item::Column::ChargeBillId)
        .filter(installment_item::Column::ChargeBillId.is_not_null())
        .into_tuple::<i64>()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .collect();
    let bills = bill::Entity::find().all(&state.db).await.map_err(err500)?;
    let refunded_bill_ids: HashSet<i64> = bills
        .iter()
        .filter_map(|bill| bill.refund_of_bill_id)
        .collect();
    let refunds = super::refunds::RefundTotals::new(dek, &bills);

    let week_start = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
    let mut rows = Vec::new();
    for bill in bills {
        let visible = bill.is_private == private_mode;
        let date = time_zone.date(bill.happened_at);
        let in_month =
            date <= today && date.year() == today.year() && date.month() == today.month();
        let in_week = date <= today && date >= week_start;
        let in_day = date == today;
        let summarize = period_summary.is_some()
            && (!private_mode || bill.is_private)
            && (in_month || in_week || in_day);
        if !visible && !summarize {
            continue;
        }
        let incoming = bill.kind == "income";
        let amount = crypto::decrypt_cents(dek, &bill.amount);
        let bill_currency = account_currencies
            .get(&bill.account_id)
            .map(String::as_str)
            .unwrap_or(&default_currency);
        let converted = rates
            .convert(refunds.amount(dek, &bill), bill_currency)
            .map_err(err500)?;
        if summarize {
            if let Some(summary) = period_summary.as_deref_mut() {
                if in_month {
                    let total = if incoming {
                        &mut summary.month_income
                    } else {
                        &mut summary.month_expense
                    };
                    *total = total
                        .checked_add(converted)
                        .ok_or_else(|| err500("汇总金额超出范围"))?;
                    if !incoming && bill.is_food {
                        summary.food_expense = summary
                            .food_expense
                            .checked_add(converted)
                            .ok_or_else(|| err500("汇总金额超出范围"))?;
                    }
                }
                if in_week {
                    let total = if incoming {
                        &mut summary.week_income
                    } else {
                        &mut summary.week_expense
                    };
                    *total = total
                        .checked_add(converted)
                        .ok_or_else(|| err500("汇总金额超出范围"))?;
                }
                if in_day {
                    let total = if incoming {
                        &mut summary.day_income
                    } else {
                        &mut summary.day_expense
                    };
                    *total = total
                        .checked_add(converted)
                        .ok_or_else(|| err500("汇总金额超出范围"))?;
                }
            }
        }
        if !visible {
            continue;
        }
        let automatic_fee = transfer_fee_bill_ids.contains(&bill.id)
            || investment_fee_bill_ids.contains(&bill.id)
            || installment_fee_bill_ids.contains(&bill.id);
        rows.push(LedgerRow {
            happened_at: bill.happened_at.format(TIME_FMT).to_string(),
            record_type: if bill.refund_of_bill_id.is_some() {
                "退款".into()
            } else if !refunds.status(dek, &bill).is_empty() {
                format!(
                    "支出{} · {}",
                    if installment_plan_ids.contains_key(&bill.id) {
                        " · 分期"
                    } else {
                        ""
                    },
                    refunds.status(dek, &bill)
                )
            } else if incoming {
                "收入".into()
            } else if investment_fee_bill_ids.contains(&bill.id) {
                "支出 · 定投手续费（自动）".into()
            } else if transfer_fee_bill_ids.contains(&bill.id) {
                "支出 · 转账手续费（自动）".into()
            } else if installment_fee_bill_ids.contains(&bill.id) {
                "支出 · 分期费用（自动）".into()
            } else if installment_plan_ids.contains_key(&bill.id) {
                "支出 · 分期".into()
            } else {
                "支出".into()
            },
            account_name: account_names
                .get(&bill.account_id)
                .cloned()
                .unwrap_or_else(|| "已删除账户".into()),
            subject: crypto::decrypt_string(dek, &bill.category),
            note: crypto::decrypt_string(dek, &bill.note),
            amount: format!(
                "{}{}",
                if incoming { "+" } else { "-" },
                currency::format(amount, bill_currency)
            ),
            money_class: if incoming {
                "text-green-600"
            } else {
                "text-red-600"
            }
            .into(),
            edit_url: if automatic_fee
                || bill.refund_of_bill_id.is_some()
                || (refunded_bill_ids.contains(&bill.id)
                    && !installment_plan_ids.contains_key(&bill.id))
            {
                String::new()
            } else {
                format!("/bills/{}/edit", bill.id)
            },
            share_url: if private_mode {
                String::new()
            } else {
                format!("/bills/{}/share", bill.id)
            },
            refund_url: if !incoming {
                format!("/bills/{}/refund", bill.id)
            } else {
                String::new()
            },
            detail_url: installment_plan_ids
                .get(&bill.id)
                .map(|plan_id| format!("/installments/{plan_id}"))
                .unwrap_or_default(),
            delete_action: if automatic_fee
                || (refunded_bill_ids.contains(&bill.id)
                    && installment_plan_ids.contains_key(&bill.id))
            {
                String::new()
            } else {
                format!("/bills/{}/delete", bill.id)
            },
            delete_confirm: if refunded_bill_ids.contains(&bill.id) {
                "确认删除这条账单及其全部退款流水？账户余额将按净影响回滚。".into()
            } else {
                "确认删除这条账单？".into()
            },
            sort_key: bill.happened_at,
            bill_kind: bill.kind,
            amount_cents: converted,
            is_expense: !incoming,
        });
    }
    if private_mode {
        rows.sort_by(|left, right| right.sort_key.cmp(&left.sort_key));
        return Ok(rows);
    }

    for transfer in transfers {
        let amount = crypto::decrypt_cents(dek, &transfer.amount);
        let to_amount = super::transfer_to_cents(dek, &transfer);
        let from_currency = account_currencies
            .get(&transfer.from_account_id)
            .map(String::as_str)
            .unwrap_or(&default_currency);
        let to_currency = account_currencies
            .get(&transfer.to_account_id)
            .map(String::as_str)
            .unwrap_or(&default_currency);
        let fee_amount = crypto::decrypt_cents(dek, &transfer.fee_amount);
        let fee_rate = crypto::decrypt_cents(dek, &transfer.fee_rate_bps);
        rows.push(LedgerRow {
            happened_at: transfer.happened_at.format(TIME_FMT).to_string(),
            record_type: "转账".into(),
            account_name: format!(
                "{} → {}",
                account_names
                    .get(&transfer.from_account_id)
                    .cloned()
                    .unwrap_or_else(|| "已删除账户".into()),
                account_names
                    .get(&transfer.to_account_id)
                    .cloned()
                    .unwrap_or_else(|| "已删除账户".into())
            ),
            subject: if fee_amount > 0 || fee_rate > 0 {
                format!(
                    "账户间 · 手续费 {}（费率 {}%）",
                    currency::format(fee_amount, from_currency),
                    super::fees::format_rate(fee_rate)
                )
            } else {
                "账户间".into()
            },
            note: crypto::decrypt_string(dek, &transfer.note),
            amount: if from_currency == to_currency {
                currency::format(amount, from_currency)
            } else {
                format!(
                    "{} → {}",
                    currency::format(amount, from_currency),
                    currency::format(to_amount, to_currency)
                )
            },
            money_class: "text-blue-600".into(),
            edit_url: String::new(),
            share_url: String::new(),
            refund_url: String::new(),
            detail_url: String::new(),
            delete_action: format!("/transfers/{}/delete", transfer.id),
            delete_confirm: if investment_transfer_ids.contains(&transfer.id) {
                "确认删除这条定投转账及对应执行记录和关联手续费（如有）？计划日期不会回退，同一银行短信不会自动重建。".into()
            } else if transfer.fee_bill_id.is_some() {
                "确认删除这条转账并一并撤销手续费？".into()
            } else {
                "确认删除这条转账？".into()
            },
            sort_key: transfer.happened_at,
            bill_kind: String::new(),
            amount_cents: rates.convert(amount, from_currency).map_err(err500)?,
            is_expense: false,
        });
    }

    let debt_records = debt_record::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?;
    let debt_request_ids = super::debts::request_ids_for_records(state, &debt_records).await?;
    for record in debt_records {
        let incoming = matches!(record.kind.as_str(), "borrow" | "repayment_received");
        let amount = crypto::decrypt_cents(dek, &record.amount);
        let record_currency = account_currencies
            .get(&record.account_id)
            .map(String::as_str)
            .unwrap_or(&default_currency);
        let converted = rates.convert(amount, record_currency).map_err(err500)?;
        let request_id = debt_request_ids.get(&record.id).copied().flatten();
        rows.push(LedgerRow {
            happened_at: record.happened_at.format(TIME_FMT).to_string(),
            record_type: debt_kind_label(&record.kind).into(),
            account_name: account_names
                .get(&record.account_id)
                .cloned()
                .unwrap_or_else(|| "已删除账户".into()),
            subject: person_names
                .get(&record.person_id)
                .cloned()
                .unwrap_or_else(|| "已删除对象".into()),
            note: crypto::decrypt_string(dek, &record.note),
            amount: format!(
                "{}{}",
                if incoming { "+" } else { "-" },
                currency::format(amount, record_currency)
            ),
            money_class: if incoming {
                "text-green-600"
            } else {
                "text-red-600"
            }
            .into(),
            edit_url: String::new(),
            share_url: String::new(),
            refund_url: String::new(),
            detail_url: request_id
                .map(|id| format!("/debt-requests#debt-request-{id}"))
                .unwrap_or_default(),
            delete_action: if request_id.is_some() {
                String::new()
            } else {
                format!("/debts/{}/delete", record.id)
            },
            delete_confirm: "确认删除这条借还记录？".into(),
            sort_key: record.happened_at,
            bill_kind: String::new(),
            amount_cents: converted,
            is_expense: false,
        });
    }

    for adjustment in balance_adjustment::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
    {
        let adjustment_currency = account_currencies
            .get(&adjustment.account_id)
            .map(String::as_str)
            .unwrap_or(&default_currency);
        let from_balance = crypto::decrypt_cents(dek, &adjustment.from_balance);
        let to_balance = crypto::decrypt_cents(dek, &adjustment.to_balance);
        rows.push(LedgerRow {
            happened_at: adjustment.happened_at.format(TIME_FMT).to_string(),
            record_type: "余额调整".into(),
            account_name: account_names
                .get(&adjustment.account_id)
                .cloned()
                .unwrap_or_else(|| "已删除账户".into()),
            subject: "强制设置余额".into(),
            note: format!(
                "{} → {}",
                currency::format(from_balance, adjustment_currency),
                currency::format(to_balance, adjustment_currency)
            ),
            amount: currency::format(to_balance, adjustment_currency),
            money_class: "text-amber-700".into(),
            edit_url: String::new(),
            share_url: String::new(),
            refund_url: String::new(),
            detail_url: String::new(),
            delete_action: String::new(),
            delete_confirm: String::new(),
            sort_key: adjustment.happened_at,
            bill_kind: String::new(),
            amount_cents: 0,
            is_expense: false,
        });
    }

    rows.sort_by(|left, right| right.sort_key.cmp(&left.sort_key));
    Ok(rows)
}

async fn category_options(
    state: &AppState,
    dek: &crypto::Dek,
) -> HandlerResult<Vec<CategoryOption>> {
    Ok(category::Entity::find()
        .order_by_asc(category::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|category| CategoryOption {
            id: category.id,
            kind: category.kind,
            name: crypto::decrypt_string(dek, &category.name),
        })
        .collect())
}

fn rank_key(counts: &(usize, usize)) -> (usize, usize) {
    *counts
}

fn add_usage(map: &mut HashMap<i64, (usize, usize)>, id: i64, recent: bool) {
    let entry = map.entry(id).or_default();
    if recent {
        entry.0 += 1;
    }
    entry.1 += 1;
}

fn add_category_name_usage(
    map: &mut HashMap<(String, String), (usize, usize)>,
    kind: String,
    name: String,
    recent: bool,
) {
    let entry = map.entry((kind, name)).or_default();
    if recent {
        entry.0 += 1;
    }
    entry.1 += 1;
}

pub(crate) async fn selected_category(
    state: &AppState,
    dek: &crypto::Dek,
    kind: &str,
    name: &str,
) -> HandlerResult<category::Model> {
    category::Entity::find()
        .filter(category::Column::Kind.eq(kind))
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .find(|category| crypto::decrypt_string(dek, &category.name) == name)
        .ok_or_else(|| bad_request("请选择分类页面中已有的对应收支分类"))
}

pub async fn list(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(time_zone): Extension<super::ClientTimeZone>,
    Query(query): Query<BillsQuery>,
) -> HandlerResult<Html<String>> {
    render_list(&state, &dek, query, false, time_zone, false).await
}

pub async fn private_list(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(time_zone): Extension<super::ClientTimeZone>,
    Extension(crate::privacy::PrivacyAccess(unlocked)): Extension<crate::privacy::PrivacyAccess>,
    Query(query): Query<BillsQuery>,
    headers: HeaderMap,
) -> HandlerResult<Response> {
    if !unlocked {
        if !accepts_json(&headers)
            && headers.get("hx-request").is_none()
            && headers
                .get(header::ACCEPT)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.contains("text/html"))
        {
            return Ok(Redirect::to("/privacy").into_response());
        }
        return Err((
            StatusCode::UNAUTHORIZED,
            "隐私模式已锁定，请进入隐私模式解锁".into(),
        ));
    }
    render_list(&state, &dek, query, true, time_zone, true)
        .await
        .map(IntoResponse::into_response)
}

pub async fn advanced_search(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(time_zone): Extension<super::ClientTimeZone>,
    Query(query): Query<BillsQuery>,
) -> HandlerResult<Html<String>> {
    render_list(&state, &dek, query, true, time_zone, false).await
}

fn normalize_query(query: &mut BillsQuery, advanced_search: bool) {
    if advanced_search {
        return;
    }
    query.mode = "and".into();
    query.flow_kind.clear();
    query.category.clear();
    query.min_income.clear();
    query.max_income.clear();
    query.min_expense.clear();
    query.max_expense.clear();
}

fn csv_field(value: &str) -> String {
    let trimmed = value.trim_start();
    let protects_formula = trimmed
        .chars()
        .next()
        .is_some_and(|first| matches!(first, '=' | '+' | '-' | '@' | '\t' | '\r'));
    let value = if protects_formula {
        format!("'{value}")
    } else {
        value.to_string()
    };
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn push_csv_row(csv: &mut String, values: &[String]) {
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            csv.push(',');
        }
        csv.push_str(&csv_field(value));
    }
    csv.push_str("\r\n");
}

async fn export_csv_response(
    state: &AppState,
    dek: &crypto::Dek,
    mut query: BillsQuery,
    advanced_search: bool,
    time_zone: super::ClientTimeZone,
) -> HandlerResult<Response> {
    normalize_query(&mut query, advanced_search);
    let time_zone = time_zone.from_query(&query.time_zone)?;
    let filter = LedgerFilter::from_query(&query, time_zone)?;
    let rows = ledger_rows(state, dek, time_zone, false, None)
        .await?
        .into_iter()
        .filter(|row| filter.matches(row))
        .collect::<Vec<_>>();

    let mut csv = String::from('\u{feff}');
    push_csv_row(
        &mut csv,
        &[
            format!("时间（{}）", time_zone.0.name()),
            "类型".into(),
            "账户".into(),
            "分类 / 对象".into(),
            "备注".into(),
            "金额".into(),
        ],
    );
    for row in rows {
        let happened_at = time_zone
            .local_datetime(row.sort_key)
            .format("%Y-%m-%d %H:%M")
            .to_string();
        push_csv_row(
            &mut csv,
            &[
                happened_at,
                row.record_type,
                row.account_name,
                row.subject,
                row.note,
                row.amount,
            ],
        );
    }

    let filename = format!(
        "haruka-ledger-{}.csv",
        chrono::Utc::now().format("%Y%m%d-%H%M%S")
    );
    let mut response = (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        csv,
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")).map_err(err500)?,
    );
    Ok(response)
}

pub async fn export_csv(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(time_zone): Extension<super::ClientTimeZone>,
    Query(query): Query<BillsQuery>,
) -> HandlerResult<Response> {
    export_csv_response(&state, &dek, query, false, time_zone).await
}

pub async fn export_advanced_csv(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(time_zone): Extension<super::ClientTimeZone>,
    Query(query): Query<BillsQuery>,
) -> HandlerResult<Response> {
    export_csv_response(&state, &dek, query, true, time_zone).await
}

async fn render_list(
    state: &AppState,
    dek: &crypto::Dek,
    mut query: BillsQuery,
    advanced_search: bool,
    time_zone: super::ClientTimeZone,
    private_mode: bool,
) -> HandlerResult<Html<String>> {
    normalize_query(&mut query, advanced_search);
    let time_zone = time_zone.from_query(&query.time_zone)?;
    query.time_zone = time_zone.0.name().into();
    let filter = LedgerFilter::from_query(&query, time_zone)?;
    let has_filters = filter.is_active();
    let default_currency = currency::default_currency(state).await.map_err(err500)?;
    let mut summary = PeriodSummary::default();
    let mut all_records =
        ledger_rows(state, dek, time_zone, private_mode, Some(&mut summary)).await?;
    let PeriodSummary {
        month_income,
        month_expense,
        week_income,
        week_expense,
        day_income,
        day_expense,
        food_expense,
    } = summary;
    let engel_coefficient = if month_expense == 0 {
        "—".into()
    } else {
        format!(
            "{}%",
            (Decimal::from(food_expense) * Decimal::from(100) / Decimal::from(month_expense))
                .round_dp(1)
        )
    };
    all_records.retain(|row| filter.matches(row));
    let total_records = all_records.len();
    let pagination = super::pagination(total_records, query.page, query.per_page);
    let records = all_records
        .into_iter()
        .skip(pagination.start)
        .take(pagination.per_page)
        .collect::<Vec<_>>();
    let search_categories = if advanced_search {
        category_options(state, dek).await?
    } else {
        Vec::new()
    };
    let html = BillsTemplate {
        private_mode,
        time_zone: query.time_zone.clone(),
        page_heading: if private_mode {
            "隐私账单".into()
        } else if advanced_search {
            "高级搜索".into()
        } else {
            "账单".into()
        },
        advanced_search,
        search_action: if private_mode {
            "/privacy/bills".into()
        } else if advanced_search {
            "/bills/search".into()
        } else {
            "/bills".into()
        },
        export_action: if advanced_search {
            "/bills/search/export.csv".into()
        } else {
            "/bills/export.csv".into()
        },
        records,
        month_income: currency::format(month_income, &default_currency),
        month_expense: currency::format(month_expense, &default_currency),
        week_income: currency::format(week_income, &default_currency),
        week_expense: currency::format(week_expense, &default_currency),
        day_income: currency::format(day_income, &default_currency),
        day_expense: currency::format(day_expense, &default_currency),
        engel_coefficient,
        search_mode: if query.mode == "or" { "or" } else { "and" }.into(),
        start_date: query.start_date.clone(),
        end_date: query.end_date.clone(),
        flow_kind: query.flow_kind.clone(),
        category: query.category.clone(),
        min_income: query.min_income.clone(),
        max_income: query.max_income.clone(),
        min_expense: query.min_expense.clone(),
        max_expense: query.max_expense.clone(),
        keyword: query.keyword.clone(),
        has_filters,
        search_categories,
        per_page: pagination.per_page,
        total_records,
        pagination: super::pagination_view(
            &pagination,
            total_records,
            if private_mode {
                "/privacy/bills"
            } else if advanced_search {
                "/bills/search"
            } else {
                "/bills"
            },
            "条流水",
            [
                ("mode", query.mode.clone()),
                ("start_date", query.start_date.clone()),
                ("end_date", query.end_date.clone()),
                ("flow_kind", query.flow_kind.clone()),
                ("category", query.category.clone()),
                ("min_income", query.min_income.clone()),
                ("max_income", query.max_income.clone()),
                ("min_expense", query.min_expense.clone()),
                ("max_expense", query.max_expense.clone()),
                ("keyword", query.keyword.clone()),
                ("time_zone", query.time_zone.clone()),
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
    Extension(time_zone): Extension<super::ClientTimeZone>,
) -> HandlerResult<Html<String>> {
    let mut accounts = account_options(&state, &dek).await?;
    let mut categories = category_options(&state, &dek).await?;
    let recent_cutoff = chrono::Utc::now().naive_utc() - Duration::days(90);
    let mut account_usage: HashMap<i64, (usize, usize)> = HashMap::new();
    let mut category_usage_by_id: HashMap<i64, (usize, usize)> = HashMap::new();
    let mut category_usage_by_name: HashMap<(String, String), (usize, usize)> = HashMap::new();
    for item in bill::Entity::find()
        .filter(bill::Column::IsPrivate.eq(false))
        .filter(bill::Column::RefundOfBillId.is_null())
        .all(&state.db)
        .await
        .map_err(err500)?
    {
        let recent = item.happened_at >= recent_cutoff;
        add_usage(&mut account_usage, item.account_id, recent);
        if let Some(category_id) = item.category_id {
            add_usage(&mut category_usage_by_id, category_id, recent);
        } else {
            let name = crypto::decrypt_string(&dek, &item.category);
            add_category_name_usage(&mut category_usage_by_name, item.kind, name, recent);
        }
    }
    for item in transfer::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
    {
        let recent = item.happened_at >= recent_cutoff;
        add_usage(&mut account_usage, item.from_account_id, recent);
        add_usage(&mut account_usage, item.to_account_id, recent);
    }
    accounts.sort_by(|a, b| {
        rank_key(account_usage.get(&b.id).unwrap_or(&(0, 0)))
            .cmp(&rank_key(account_usage.get(&a.id).unwrap_or(&(0, 0))))
    });
    categories.sort_by(|a, b| {
        let score = |cat: &CategoryOption| {
            let by_id = category_usage_by_id.get(&cat.id).copied().unwrap_or((0, 0));
            let by_name = category_usage_by_name
                .get(&(cat.kind.clone(), cat.name.clone()))
                .copied()
                .unwrap_or((0, 0));
            (by_id.0 + by_name.0, by_id.1 + by_name.1)
        };
        score(b).cmp(&score(a))
    });
    let mut transfer_source_accounts = Vec::new();
    {
        let _balance_guard = state.balance_writes.lock().await;
        for account in &accounts {
            let eligible = match account.kind.as_str() {
                "credit_card" => {
                    super::accounts::current_balance(&state, &dek, account.id).await? > 0
                }
                "credit_service" => false,
                _ => true,
            };
            if eligible {
                transfer_source_accounts.push(account.clone());
            }
        }
    }
    let ordinary_accounts: Vec<AccountOption> = accounts
        .iter()
        .filter(|a| a.kind != "credit_card" && a.kind != "credit_service")
        .cloned()
        .collect();
    let savings = savings_project::Entity::find()
        .order_by_asc(savings_project::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let account_names: HashMap<i64, String> = accounts
        .iter()
        .map(|account| (account.id, account.name.clone()))
        .collect();
    let savings_projects = savings
        .into_iter()
        .filter(|project| project.status != "realized")
        .map(|project| SavingsQuickOption {
            id: project.id,
            name: crypto::decrypt_string(&dek, &project.name),
            currency: account_names
                .get(&project.account_id)
                .and_then(|_| accounts.iter().find(|a| a.id == project.account_id))
                .map(|a| a.currency.clone())
                .unwrap_or_default(),
            account_name: account_names
                .get(&project.account_id)
                .cloned()
                .unwrap_or_default(),
        })
        .collect();
    let repayment_accounts: Vec<AccountOption> = accounts
        .iter()
        .filter(|a| a.kind == "credit_card" || a.kind == "credit_service")
        .cloned()
        .collect();
    let quick_bill_accounts: Vec<AccountOption> = accounts.iter().take(6).cloned().collect();
    let quick_transfer_from_accounts: Vec<AccountOption> =
        transfer_source_accounts.iter().take(6).cloned().collect();
    let quick_transfer_to_accounts: Vec<AccountOption> =
        ordinary_accounts.iter().take(6).cloned().collect();
    let quick_repayment_to_accounts: Vec<AccountOption> =
        repayment_accounts.iter().take(6).cloned().collect();
    let quick_repayment_from_accounts: Vec<AccountOption> =
        ordinary_accounts.iter().take(6).cloned().collect();
    let quick_expense_categories: Vec<CategoryOption> = categories
        .iter()
        .filter(|c| c.kind == "expense")
        .take(8)
        .cloned()
        .collect();
    let quick_income_categories: Vec<CategoryOption> = categories
        .iter()
        .filter(|c| c.kind == "income")
        .take(8)
        .cloned()
        .collect();
    let html = QuickEntryPageTemplate {
        accounts,
        quick_bill_accounts,
        ordinary_accounts,
        quick_transfer_from_accounts,
        quick_transfer_to_accounts,
        savings_projects,
        transfer_source_accounts,
        repayment_accounts,
        quick_repayment_to_accounts,
        quick_repayment_from_accounts,
        categories,
        quick_expense_categories,
        quick_income_categories,
        happened_at: chrono::Utc::now().naive_utc().format(TIME_FMT).to_string(),
        quick_entry_heading: "记一笔".into(),
        quick_redirect_to: "/bills/new".into(),
        first_due_date: (time_zone.today() + chrono::Months::new(1))
            .format("%Y-%m-%d")
            .to_string(),
        entry_time_lock_days: super::entry_time_lock_days(&state.db).await?,
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn create(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    headers: HeaderMap,
    Form(form): Form<BillFormData>,
) -> HandlerResult<Response> {
    let _balance_guard = state.balance_writes.lock().await;
    let parsed = parse_form(form)?;
    super::validate_entry_time_lock(&state.db, parsed.happened_at).await?;
    let redirect_to = parsed.redirect_to.clone();
    let account = account::Entity::find_by_id(parsed.account_id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("账户不存在"))?;
    if parsed.installment.is_some()
        && (parsed.kind != "expense"
            || !matches!(account.kind.as_str(), "credit_card" | "credit_service"))
    {
        return Err(bad_request("只有信用卡或信贷服务的支出可以设置分期"));
    }
    let category = selected_category(&state, &dek, &parsed.kind, &parsed.category).await?;
    super::accounts::ensure_balance_delta(
        &state,
        &dek,
        parsed.account_id,
        signed_amount(&parsed.kind, parsed.amount)?,
    )
    .await?;
    let transaction = state.db.begin().await.map_err(err500)?;
    let created_bill = bill::ActiveModel {
        account_id: Set(parsed.account_id),
        kind: Set(parsed.kind.clone()),
        amount: Set(crypto::encrypt_cents(&dek, parsed.amount)),
        category: Set(crypto::encrypt(&dek, parsed.category.as_bytes())),
        category_id: Set(Some(category.id)),
        is_food: Set(category.is_food),
        is_private: Set(parsed.is_private),
        note: Set(crypto::encrypt(&dek, parsed.note.as_bytes())),
        happened_at: Set(parsed.happened_at),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&transaction)
    .await
    .map_err(err500)?;
    let plan_id = if let Some(installment) = parsed.installment {
        Some(
            super::installments::create_plan(
                &transaction,
                &dek,
                created_bill.id,
                parsed.account_id,
                parsed.amount,
                installment,
            )
            .await?,
        )
    } else {
        None
    };
    transaction.commit().await.map_err(err500)?;
    let redirect = plan_id
        .map(|id| format!("/installments/{id}"))
        .unwrap_or(redirect_to);
    if accepts_json(&headers) {
        Ok(Json(BillCreateResponse {
            ok: true,
            message: "收支已记录".into(),
            redirect,
            count: 1,
        })
        .into_response())
    } else {
        Ok(Redirect::to(&redirect).into_response())
    }
}

pub async fn create_batch(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Json(form): Json<BatchBillFormData>,
) -> HandlerResult<Json<BillCreateResponse>> {
    let _balance_guard = state.balance_writes.lock().await;
    if form.entries.is_empty() {
        return Err(bad_request("请至少加入一条待提交记录"));
    }
    if form.entries.len() > 100 {
        return Err(bad_request("单次最多批量记录 100 条收支"));
    }

    let accounts = account::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|account| (account.id, account))
        .collect::<HashMap<_, _>>();
    let mut categories = HashMap::<String, HashMap<String, (i64, bool)>>::new();
    for category in category::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
    {
        categories.entry(category.kind).or_default().insert(
            crypto::decrypt_string(&dek, &category.name),
            (category.id, category.is_food),
        );
    }

    let lock_days = super::entry_time_lock_days(&state.db).await?;
    let mut parsed_entries = Vec::with_capacity(form.entries.len());
    let mut account_deltas = HashMap::<i64, i64>::new();
    for entry in form.entries {
        let parsed = parse_form(BillFormData {
            account_id: entry.account_id,
            kind: entry.kind,
            amount: entry.amount,
            category: entry.category,
            note: entry.note,
            happened_at: entry.happened_at,
            is_private: entry.is_private,
            use_installment: false,
            installment_term: String::new(),
            installment_method: String::new(),
            installment_annual_rate: String::new(),
            installment_fee: String::new(),
            installment_first_due_date: String::new(),
            redirect_to: None,
        })?;
        super::validate_occurred_at_with_lock(parsed.happened_at, lock_days)?;
        if !accounts.contains_key(&parsed.account_id) {
            return Err(bad_request("批量记录中包含不存在的账户"));
        }
        let (category_id, is_food) = categories
            .get(parsed.kind.as_str())
            .and_then(|names| names.get(parsed.category.as_str()))
            .copied()
            .ok_or_else(|| bad_request("批量记录中包含无效的收支分类"))?;
        let delta = signed_amount(&parsed.kind, parsed.amount)?;
        let total_delta = account_deltas
            .get(&parsed.account_id)
            .copied()
            .unwrap_or_default()
            .checked_add(delta)
            .ok_or_else(|| bad_request("批量记录金额超出范围"))?;
        account_deltas.insert(parsed.account_id, total_delta);
        parsed_entries.push((parsed, category_id, is_food));
    }

    for (account_id, delta) in account_deltas {
        super::accounts::ensure_balance_delta(&state, &dek, account_id, delta).await?;
    }

    let count = parsed_entries.len();
    let transaction = state.db.begin().await.map_err(err500)?;
    for (parsed, category_id, is_food) in parsed_entries {
        bill::ActiveModel {
            account_id: Set(parsed.account_id),
            kind: Set(parsed.kind),
            amount: Set(crypto::encrypt_cents(&dek, parsed.amount)),
            category: Set(crypto::encrypt(&dek, parsed.category.as_bytes())),
            category_id: Set(Some(category_id)),
            is_food: Set(is_food),
            is_private: Set(parsed.is_private),
            note: Set(crypto::encrypt(&dek, parsed.note.as_bytes())),
            happened_at: Set(parsed.happened_at),
            created_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
        .insert(&transaction)
        .await
        .map_err(err500)?;
    }
    transaction.commit().await.map_err(err500)?;
    Ok(Json(BillCreateResponse {
        ok: true,
        message: format!("已批量记录 {count} 条收支"),
        redirect: "/bills".into(),
        count,
    }))
}

async fn ensure_not_transfer_fee(state: &AppState, bill_id: i64) -> HandlerResult<()> {
    if transfer::Entity::find()
        .filter(transfer::Column::FeeBillId.eq(bill_id))
        .one(&state.db)
        .await
        .map_err(err500)?
        .is_some()
    {
        return Err(bad_request(
            "转账手续费流水不能单独编辑或删除，请从账单列表删除对应转账以一并撤销手续费",
        ));
    }
    Ok(())
}

pub(crate) fn require_bill_access(bill: &bill::Model, unlocked: bool) -> HandlerResult<()> {
    if bill.is_private && !unlocked {
        return Err((StatusCode::NOT_FOUND, "账单不存在".into()));
    }
    Ok(())
}

pub async fn edit_form(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(crate::privacy::PrivacyAccess(unlocked)): Extension<crate::privacy::PrivacyAccess>,
    Path(id): Path<i64>,
) -> HandlerResult<Html<String>> {
    ensure_not_transfer_fee(&state, id).await?;
    if investment_execution::Entity::find()
        .filter(investment_execution::Column::FeeBillId.eq(id))
        .one(&state.db)
        .await
        .map_err(err500)?
        .is_some()
    {
        return Err(bad_request(
            "定投手续费流水不能单独编辑，请删除对应定投本金转账以一并撤销手续费",
        ));
    }
    if installment_item::Entity::find()
        .filter(installment_item::Column::ChargeBillId.eq(id))
        .one(&state.db)
        .await
        .map_err(err500)?
        .is_some()
    {
        return Err(bad_request(
            "分期还款费用流水不能单独编辑，请在分期详情中撤销后重新还款",
        ));
    }
    let b = bill::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "账单不存在".into()))?;
    require_bill_access(&b, unlocked)?;
    let plan = installment_plan::Entity::find()
        .filter(installment_plan::Column::BillId.eq(id))
        .one(&state.db)
        .await
        .map_err(err500)?;
    let metadata_only = plan.is_some();
    if !metadata_only || b.refund_of_bill_id.is_some() {
        super::refunds::ensure_editable(&state, &b).await?;
    }
    let accounts = if metadata_only {
        Vec::new()
    } else {
        account_options(&state, &dek).await?
    };
    let mut categories = category_options(&state, &dek).await?;
    if metadata_only {
        categories.retain(|category| category.kind == "expense");
    }
    let cancel_url = plan
        .map(|plan| format!("/installments/{}", plan.id))
        .unwrap_or_else(|| {
            if b.is_private {
                "/privacy/bills".into()
            } else {
                "/bills".into()
            }
        });
    let html = BillFormTemplate {
        heading: if metadata_only {
            "编辑分期账单分类与备注".into()
        } else {
            "编辑账单".into()
        },
        action: format!("/bills/{id}/edit"),
        accounts,
        categories,
        account_id: b.account_id,
        kind: b.kind,
        amount: super::fmt_cents(crypto::decrypt_cents(&dek, &b.amount)),
        category: crypto::decrypt_string(&dek, &b.category),
        note: crypto::decrypt_string(&dek, &b.note),
        happened_at: b.happened_at.format(TIME_FMT).to_string(),
        is_private: b.is_private,
        metadata_only,
        cancel_url,
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn update(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(crate::privacy::PrivacyAccess(unlocked)): Extension<crate::privacy::PrivacyAccess>,
    Path(id): Path<i64>,
    Form(form): Form<BillUpdateFormData>,
) -> HandlerResult<Redirect> {
    let _balance_guard = state.balance_writes.lock().await;
    ensure_not_transfer_fee(&state, id).await?;
    if investment_execution::Entity::find()
        .filter(investment_execution::Column::FeeBillId.eq(id))
        .one(&state.db)
        .await
        .map_err(err500)?
        .is_some()
    {
        return Err(bad_request(
            "定投手续费流水不能单独编辑，请删除对应定投本金转账以一并撤销手续费",
        ));
    }
    if installment_item::Entity::find()
        .filter(installment_item::Column::ChargeBillId.eq(id))
        .one(&state.db)
        .await
        .map_err(err500)?
        .is_some()
    {
        return Err(bad_request(
            "分期还款费用流水不能单独编辑，请在分期详情中撤销后重新还款",
        ));
    }
    let b = bill::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "账单不存在".into()))?;
    require_bill_access(&b, unlocked)?;
    if let Some(plan) = installment_plan::Entity::find()
        .filter(installment_plan::Column::BillId.eq(id))
        .one(&state.db)
        .await
        .map_err(err500)?
    {
        if b.refund_of_bill_id.is_some() {
            super::refunds::ensure_editable(&state, &b).await?;
        }
        if form.account_id.is_some()
            || form.kind.is_some()
            || form.amount.is_some()
            || form.happened_at.is_some()
            || form.is_private.is_some()
        {
            return Err(bad_request("分期账单仅允许修改分类与备注"));
        }
        let category_name = form.category.trim();
        let category = selected_category(&state, &dek, "expense", category_name).await?;
        let is_private = b.is_private;
        let mut active = b.into_active_model();
        active.category = Set(crypto::encrypt(&dek, category_name.as_bytes()));
        active.category_id = Set(Some(category.id));
        active.is_food = Set(category.is_food);
        active.note = Set(crypto::encrypt(&dek, form.note.trim().as_bytes()));
        active.update(&state.db).await.map_err(err500)?;
        return Ok(Redirect::to(&if is_private {
            "/privacy/bills".into()
        } else {
            format!("/installments/{}", plan.id)
        }));
    }
    super::refunds::ensure_editable(&state, &b).await?;
    let parsed = parse_form(BillFormData {
        account_id: form.account_id.ok_or_else(|| bad_request("账户不能为空"))?,
        kind: form.kind.ok_or_else(|| bad_request("类型不能为空"))?,
        amount: form.amount.ok_or_else(|| bad_request("金额不能为空"))?,
        category: form.category,
        note: form.note,
        happened_at: form
            .happened_at
            .ok_or_else(|| bad_request("时间不能为空"))?,
        is_private: form.is_private.unwrap_or(false),
        use_installment: false,
        installment_term: String::new(),
        installment_method: String::new(),
        installment_annual_rate: String::new(),
        installment_fee: String::new(),
        installment_first_due_date: String::new(),
        redirect_to: None,
    })?;
    if parsed.happened_at != b.happened_at {
        super::validate_entry_time_lock(&state.db, parsed.happened_at).await?;
    }
    let category = selected_category(&state, &dek, &parsed.kind, &parsed.category).await?;
    let old_amount = crypto::decrypt_cents(&dek, &b.amount);
    let old_signed = signed_amount(&b.kind, old_amount)?;
    let new_signed = signed_amount(&parsed.kind, parsed.amount)?;
    if b.account_id == parsed.account_id {
        let delta = new_signed
            .checked_sub(old_signed)
            .ok_or_else(|| bad_request("金额超出范围"))?;
        super::accounts::ensure_balance_delta(&state, &dek, b.account_id, delta).await?;
    } else {
        super::accounts::ensure_balance_delta(
            &state,
            &dek,
            b.account_id,
            old_signed
                .checked_neg()
                .ok_or_else(|| bad_request("金额超出范围"))?,
        )
        .await?;
        super::accounts::ensure_balance_delta(&state, &dek, parsed.account_id, new_signed).await?;
    }
    let mut active = b.into_active_model();
    active.account_id = Set(parsed.account_id);
    active.kind = Set(parsed.kind);
    active.amount = Set(crypto::encrypt_cents(&dek, parsed.amount));
    active.category = Set(crypto::encrypt(&dek, parsed.category.as_bytes()));
    active.category_id = Set(Some(category.id));
    active.is_food = Set(category.is_food);
    active.is_private = Set(parsed.is_private);
    active.note = Set(crypto::encrypt(&dek, parsed.note.as_bytes()));
    active.happened_at = Set(parsed.happened_at);
    let transaction = state.db.begin().await.map_err(err500)?;
    active.update(&transaction).await.map_err(err500)?;
    if parsed.is_private {
        bill_share::Entity::delete_many()
            .filter(bill_share::Column::SourceBillId.eq(id))
            .exec(&transaction)
            .await
            .map_err(err500)?;
    }
    transaction.commit().await.map_err(err500)?;
    Ok(Redirect::to(if parsed.is_private {
        "/privacy/bills"
    } else {
        "/bills"
    }))
}

pub async fn delete(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(crate::privacy::PrivacyAccess(unlocked)): Extension<crate::privacy::PrivacyAccess>,
    Path(id): Path<i64>,
    Form(form): Form<DeleteFormData>,
) -> HandlerResult<Redirect> {
    let _balance_guard = state.balance_writes.lock().await;
    ensure_not_transfer_fee(&state, id).await?;
    if investment_execution::Entity::find()
        .filter(investment_execution::Column::FeeBillId.eq(id))
        .one(&state.db)
        .await
        .map_err(err500)?
        .is_some()
    {
        return Err(bad_request(
            "定投手续费流水不能单独删除，请删除对应定投本金转账以一并撤销手续费",
        ));
    }
    if installment_item::Entity::find()
        .filter(installment_item::Column::ChargeBillId.eq(id))
        .one(&state.db)
        .await
        .map_err(err500)?
        .is_some()
    {
        return Err(bad_request(
            "分期还款费用流水不能单独删除，请在分期详情中撤销对应还款",
        ));
    }
    let b = bill::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "账单不存在".into()))?;
    require_bill_access(&b, unlocked)?;
    let refunds = bill::Entity::find()
        .filter(bill::Column::RefundOfBillId.eq(id))
        .all(&state.db)
        .await
        .map_err(err500)?;
    if let Some(plan) = installment_plan::Entity::find()
        .filter(installment_plan::Column::BillId.eq(id))
        .one(&state.db)
        .await
        .map_err(err500)?
    {
        if !refunds.is_empty() {
            return Err(bad_request(
                "分期原消费已有退款，请通过分期详情的删除流程处理",
            ));
        }
        if installment_item::Entity::find()
            .filter(installment_item::Column::PlanId.eq(plan.id))
            .filter(installment_item::Column::PaidAt.is_not_null())
            .one(&state.db)
            .await
            .map_err(err500)?
            .is_some()
        {
            return Err(bad_request(
                "该分期已有实际还款，请先在分期详情逐期撤销还款，再删除原账单",
            ));
        }
    }
    // 有退款的原账单允许直接删除：退款流水与原账单同账户（record_refund_on
    // 保证），在同一事务中一并物理删除，余额按合并后的净影响回滚校验。
    let mut delta = signed_amount(&b.kind, crypto::decrypt_cents(&dek, &b.amount))?
        .checked_neg()
        .ok_or_else(|| bad_request("金额超出范围"))?;
    for refund in &refunds {
        let signed = signed_amount(&refund.kind, crypto::decrypt_cents(&dek, &refund.amount))?;
        delta = delta
            .checked_sub(signed)
            .ok_or_else(|| bad_request("金额超出范围"))?;
    }
    let transaction = state.db.begin().await.map_err(err500)?;
    super::accounts::ensure_balance_delta_on(&transaction, &dek, b.account_id, delta).await?;
    for refund in &refunds {
        bill::Entity::delete_by_id(refund.id)
            .exec(&transaction)
            .await
            .map_err(err500)?;
    }
    bill::Entity::delete_by_id(id)
        .exec(&transaction)
        .await
        .map_err(err500)?;
    transaction.commit().await.map_err(err500)?;
    Ok(Redirect::to(if b.is_private {
        "/privacy/bills"
    } else {
        ledger_redirect(form.redirect_to.as_deref())
    }))
}
