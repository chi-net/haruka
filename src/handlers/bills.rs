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
    sea_query::Expr, ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, EntityTrait,
    IntoActiveModel, QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
};

use crate::{
    crypto, currency,
    entity::{
        aa_split, account, account_detail, balance_adjustment, bill, bill_share, category,
        debt_person, debt_record, installment_item, installment_plan, investment_execution,
        savings_project, transfer,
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

pub(crate) struct AaLinkView {
    pub(crate) bill_id: i64,
    pub(crate) label: String,
    pub(crate) url: String,
    pub(crate) is_hash: bool,
}

pub(crate) struct LedgerRow {
    pub(crate) bill_id: i64,
    pub(crate) happened_at: String,
    pub(crate) record_type: String,
    pub(crate) account_name: String,
    pub(crate) account_group: String,
    pub(crate) account_leaf: String,
    pub(crate) subject: String,
    pub(crate) subject_group: String,
    pub(crate) subject_leaf: String,
    pub(crate) note: String,
    pub(crate) amount: String,
    pub(crate) aa_net_amount: String,
    pub(crate) aa_net_class: String,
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
    pub(crate) is_aa: bool,
    pub(crate) aa_of_bill_id: Option<i64>,
    pub(crate) refund_of_bill_id: Option<i64>,
    pub(crate) aa_parent: Option<AaLinkView>,
    pub(crate) aa_children: Vec<AaLinkView>,
    pub(crate) aa_children_summary: String,
    pub(crate) aa_group_url: String,
}

impl LedgerRow {
    pub(crate) fn has_actions(&self) -> bool {
        self.bill_id > 0
            || self.aa_parent.is_some()
            || !self.aa_children.is_empty()
            || !self.detail_url.is_empty()
            || !self.share_url.is_empty()
            || !self.refund_url.is_empty()
            || !self.edit_url.is_empty()
            || !self.delete_action.is_empty()
    }
}

fn format_effective_display(
    flow: Option<super::refunds::EffectiveFlow>,
    net_currency: &str,
) -> (String, String) {
    match flow {
        Some(flow) => {
            let is_income = flow.kind == super::refunds::EffectiveKind::Income;
            (
                format!(
                    "{}{}",
                    if is_income { "+" } else { "-" },
                    currency::format(flow.cents, net_currency)
                ),
                if is_income {
                    "text-green-600"
                } else {
                    "text-red-600"
                }
                .into(),
            )
        }
        None => (currency::format(0, net_currency), "text-gray-400".into()),
    }
}

pub(crate) fn expense_record_type(
    is_installment: bool,
    is_aa: bool,
    refund_status: &str,
) -> String {
    let mut tags = Vec::with_capacity(3);
    if is_installment {
        tags.push("分期");
    }
    if is_aa {
        tags.push("抵扣");
    }
    if !refund_status.is_empty() {
        tags.push(refund_status);
    }
    if tags.is_empty() {
        "支出".into()
    } else {
        format!("支出({})", tags.join("、"))
    }
}

fn split_account_display(name: &str) -> (String, String) {
    if !name.contains(" → ") {
        if let Some((group, leaf)) = name.split_once(" / ") {
            return (group.to_string(), leaf.to_string());
        }
    }
    (String::new(), name.to_string())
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
    is_transit_card: bool,
}

fn ensure_transit_card_category(
    account: &account::Model,
    kind: &str,
    category_name: &str,
) -> HandlerResult<()> {
    if account.kind == "stored_value"
        && account.is_transit_card
        && kind == "expense"
        && category_name != "交通"
        && !category_name.starts_with("交通-")
    {
        return Err(bad_request("交通卡账户的支出仅允许选择「交通」分类"));
    }
    Ok(())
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
    aa_only: bool,
    aa_group: i64,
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

#[derive(Clone, Serialize)]
struct AaIncomeOption {
    id: i64,
    kind: String,
    happened_at: String,
    account_name: String,
    category: String,
    note: String,
    amount: String,
    checked: bool,
}

#[derive(Clone, Serialize)]
struct AaExpenseOption {
    id: i64,
    kind: String,
    label: String,
    selected: bool,
}

#[derive(Template)]
#[template(path = "quick_entry_page.html")]
struct QuickEntryPageTemplate {
    accounts: Vec<AccountOption>,
    quick_bill_accounts: Vec<AccountOption>,
    stored_value_accounts: Vec<AccountOption>,
    quick_topup_to_accounts: Vec<AccountOption>,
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
    aa_income_options: Vec<AaIncomeOption>,
    aa_expense_options: Vec<AaExpenseOption>,
    transit_bus_lines: Vec<String>,
    transit_subway_stations: Vec<String>,
    transit_rail_stations: Vec<String>,
    happened_at: String,
    quick_entry_heading: String,
    quick_redirect_to: String,
    first_due_date: String,
    entry_time_lock_days: i32,
}

#[derive(Template)]
#[template(path = "bill_detail.html")]
struct BillDetailTemplate {
    is_private: bool,
    is_food: bool,
    back_url: String,
    back_label: String,
    record_type: String,
    happened_at: String,
    account_id: i64,
    account_name: String,
    category: String,
    note: String,
    amount: String,
    aa_net_amount: String,
    aa_net_class: String,
    aa_net_label: String,
    refund_summary: String,
    money_class: String,
    edit_url: String,
    refund_url: String,
    share_url: String,
    aa_new_url: String,
    delete_action: String,
    delete_confirm: String,
    installment_url: String,
    aa_group_url: String,
    aa_splits: Vec<BillAaSplitLink>,
    aa_parent: Option<BillRelatedItem>,
    aa_children: Vec<BillRelatedItem>,
    refund_parent: Option<BillRelatedItem>,
    refund_children: Vec<BillRelatedItem>,
}

struct BillAaSplitLink {
    id: i64,
    title: String,
}

struct BillRelatedItem {
    id: i64,
    title: String,
    happened_at: String,
    account_name: String,
    amount: String,
    money_class: String,
}

#[derive(Deserialize)]
struct SplitTitlePayload {
    #[serde(default)]
    title: String,
}

#[derive(Template)]
#[template(path = "bill_form.html")]
struct BillFormTemplate {
    heading: String,
    action: String,
    accounts: Vec<AccountOption>,
    categories: Vec<CategoryOption>,
    account_id: i64,
    account_is_transit: bool,
    kind: String,
    amount: String,
    category: String,
    note: String,
    happened_at: String,
    is_private: bool,
    is_aa: bool,
    aa_of_bill_id: i64,
    allow_offset: bool,
    aa_income_options: Vec<AaIncomeOption>,
    aa_expense_options: Vec<AaExpenseOption>,
    metadata_only: bool,
    metadata_hint: String,
    cancel_url: String,
}

#[derive(Default)]
pub struct BillFormData {
    account_id: String,
    kind: String,
    amount: String,
    category: String,
    note: String,
    happened_at: String,
    is_private: bool,
    is_aa: bool,
    aa_income_ids: Vec<String>,
    aa_of_bill_id: String,
    use_installment: bool,
    installment_term: String,
    installment_method: String,
    installment_annual_rate: String,
    installment_fee: String,
    installment_first_due_date: String,
    redirect_to: Option<String>,
}

#[derive(Default)]
pub struct BillUpdateFormData {
    category: String,
    note: String,
    account_id: Option<String>,
    kind: Option<String>,
    amount: Option<String>,
    happened_at: Option<String>,
    is_private: Option<bool>,
    aa_form_present: bool,
    is_aa: Option<bool>,
    aa_income_ids: Vec<String>,
    aa_of_bill_id: Option<String>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    aa_expense_option: Option<AaExpenseOption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    aa_income_option: Option<AaIncomeOption>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    linked_aa_income_ids: Vec<i64>,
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
    aa_only: String,
    #[serde(default)]
    aa_group: String,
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
    aa_only: bool,
    aa_group: i64,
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
        let aa_only = matches!(query.aa_only.trim(), "true" | "1" | "on");
        let aa_group = match query.aa_group.trim() {
            "" => 0,
            raw => raw
                .parse::<i64>()
                .map_err(|_| bad_request("抵扣账单组参数无效"))?
                .max(0),
        };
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
            aa_only,
            aa_group,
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
            || self.aa_only
            || self.aa_group > 0
    }

    fn group_members(&self, rows: &[LedgerRow]) -> HashSet<i64> {
        let mut members = HashSet::new();
        if self.aa_group <= 0 {
            return members;
        }
        members.insert(self.aa_group);
        for row in rows {
            if row.bill_id > 0
                && (row.aa_of_bill_id == Some(self.aa_group)
                    || row.refund_of_bill_id == Some(self.aa_group))
            {
                members.insert(row.bill_id);
            }
        }
        // 同时纳入子支出关联的退款流水（如收入母单 ← 部分退款支出 ← 退款流水）
        let snapshot: Vec<i64> = members.iter().copied().collect();
        for row in rows {
            if row.bill_id > 0
                && row
                    .refund_of_bill_id
                    .is_some_and(|pid| snapshot.contains(&pid))
            {
                members.insert(row.bill_id);
            }
        }
        members
    }

    fn matches(&self, row: &LedgerRow, group_members: &HashSet<i64>) -> bool {
        if self.aa_group > 0 {
            return row.bill_id > 0 && group_members.contains(&row.bill_id);
        }
        let mut conditions = Vec::with_capacity(4);
        if self.aa_only {
            conditions.push(
                row.is_aa
                    || row.aa_of_bill_id.is_some()
                    || row.refund_of_bill_id.is_some()
                    || !row.aa_children.is_empty(),
            );
        }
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
    is_aa: bool,
    aa_income_ids: Vec<i64>,
    aa_of_bill_id: Option<i64>,
    redirect_to: String,
    installment: Option<super::installments::NewPlan>,
}

fn parse_bool_field(value: &str) -> HandlerResult<bool> {
    match value.trim() {
        "true" | "1" | "on" => Ok(true),
        "false" | "0" | "" => Ok(false),
        _ => Err(bad_request("布尔选项格式不正确")),
    }
}

fn parse_id_list(values: &[String]) -> HandlerResult<Vec<i64>> {
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    for raw in values {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let id = trimmed
                .parse::<i64>()
                .map_err(|_| bad_request("抵扣收入账单编号无效"))?;
            if id <= 0 {
                return Err(bad_request("抵扣收入账单编号无效"));
            }
            if seen.insert(id) {
                ids.push(id);
            }
        }
    }
    Ok(ids)
}

fn parse_optional_aa_expense_id(value: &str) -> HandlerResult<Option<i64>> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed == "0" {
        return Ok(None);
    }
    let id = trimmed
        .parse::<i64>()
        .map_err(|_| bad_request("关联的抵扣支出账单编号无效"))?;
    if id <= 0 {
        return Err(bad_request("关联的抵扣支出账单编号无效"));
    }
    Ok(Some(id))
}

impl BillFormData {
    fn from_fields(fields: Vec<(String, String)>) -> HandlerResult<Self> {
        let mut form = Self::default();
        for (key, value) in fields {
            match key.as_str() {
                "account_id" => form.account_id = value,
                "kind" => form.kind = value,
                "amount" => form.amount = value,
                "category" => form.category = value,
                "note" => form.note = value,
                "happened_at" => form.happened_at = value,
                "is_private" => form.is_private = parse_bool_field(&value)?,
                "is_aa" => form.is_aa = parse_bool_field(&value)?,
                "aa_income_ids" => form.aa_income_ids.push(value),
                "aa_of_bill_id" => form.aa_of_bill_id = value,
                "use_installment" => form.use_installment = parse_bool_field(&value)?,
                "installment_term" => form.installment_term = value,
                "installment_method" => form.installment_method = value,
                "installment_annual_rate" => form.installment_annual_rate = value,
                "installment_fee" => form.installment_fee = value,
                "installment_first_due_date" => form.installment_first_due_date = value,
                "redirect_to" => form.redirect_to = Some(value),
                _ => {}
            }
        }
        Ok(form)
    }
}

impl BillUpdateFormData {
    fn from_fields(fields: Vec<(String, String)>) -> HandlerResult<Self> {
        let mut form = Self::default();
        let mut has_category = false;
        let mut has_note = false;
        for (key, value) in fields {
            match key.as_str() {
                "category" => {
                    form.category = value;
                    has_category = true;
                }
                "note" => {
                    form.note = value;
                    has_note = true;
                }
                "account_id" => form.account_id = Some(value),
                "kind" => form.kind = Some(value),
                "amount" => form.amount = Some(value),
                "happened_at" => form.happened_at = Some(value),
                "is_private" => form.is_private = Some(parse_bool_field(&value)?),
                "aa_form_present" => form.aa_form_present = parse_bool_field(&value)?,
                "is_aa" => form.is_aa = Some(parse_bool_field(&value)?),
                "aa_income_ids" => form.aa_income_ids.push(value),
                "aa_of_bill_id" => form.aa_of_bill_id = Some(value),
                _ => return Err(bad_request("包含不支持的表单字段")),
            }
        }
        if !has_category || !has_note {
            return Err(bad_request("缺少分类或备注字段"));
        }
        Ok(form)
    }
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
    let aa_income_ids = parse_id_list(&form.aa_income_ids)?;
    let is_aa = form.is_aa || !aa_income_ids.is_empty();
    let aa_of_bill_id = parse_optional_aa_expense_id(&form.aa_of_bill_id)?;
    if is_aa && aa_of_bill_id.is_some() {
        return Err(bad_request(
            "一笔账单不能同时作为抵扣母账单并挂钩到其他母账单",
        ));
    }
    Ok(ParsedBill {
        account_id,
        kind: form.kind,
        amount,
        category: form.category.trim().to_string(),
        note: form.note.trim().to_string(),
        happened_at,
        is_private: form.is_private,
        is_aa,
        aa_income_ids,
        aa_of_bill_id,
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
        .map(|a| {
            let is_transit_card = a.kind == "stored_value" && a.is_transit_card;
            AccountOption {
                id: a.id,
                name: names.remove(&a.id).unwrap_or_default(),
                kind: a.kind,
                currency: a.currency,
                transfer_fee_rate: super::fees::format_rate(crypto::decrypt_cents(
                    dek,
                    &a.transfer_fee_rate_bps,
                )),
                is_transit_card,
            }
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
        let effective_flow = refunds
            .converted_effective_flow(&bill, &account_currencies, &default_currency, &rates)
            .map_err(err500)?;
        let converted = effective_flow.map(|f| f.cents).unwrap_or(0);
        if summarize {
            if let (Some(summary), Some(flow)) = (period_summary.as_deref_mut(), effective_flow) {
                let eff_incoming = flow.kind == super::refunds::EffectiveKind::Income;
                if in_month {
                    let total = if eff_incoming {
                        &mut summary.month_income
                    } else {
                        &mut summary.month_expense
                    };
                    *total = total
                        .checked_add(flow.cents)
                        .ok_or_else(|| err500("汇总金额超出范围"))?;
                    if !eff_incoming && bill.is_food {
                        summary.food_expense = summary
                            .food_expense
                            .checked_add(flow.cents)
                            .ok_or_else(|| err500("汇总金额超出范围"))?;
                    }
                }
                if in_week {
                    let total = if eff_incoming {
                        &mut summary.week_income
                    } else {
                        &mut summary.week_expense
                    };
                    *total = total
                        .checked_add(flow.cents)
                        .ok_or_else(|| err500("汇总金额超出范围"))?;
                }
                if in_day {
                    let total = if eff_incoming {
                        &mut summary.day_income
                    } else {
                        &mut summary.day_expense
                    };
                    *total = total
                        .checked_add(flow.cents)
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
        let (aa_net_amount, aa_net_class) = if refunds.is_offset_or_refund_participant(&bill) {
            let (display_flow, net_currency) = match refunds.same_currency_effective_flow(
                &bill,
                &account_currencies,
                &default_currency,
            ) {
                Some(flow) => (flow, bill_currency),
                None => (effective_flow, default_currency.as_str()),
            };
            format_effective_display(display_flow, net_currency)
        } else {
            (String::new(), String::new())
        };
        let account_name = account_names
            .get(&bill.account_id)
            .cloned()
            .unwrap_or_else(|| "已删除账户".into());
        let (account_group, account_leaf) = split_account_display(&account_name);
        let refund_status = refunds.status(dek, &bill);
        let is_installment = installment_plan_ids.contains_key(&bill.id);
        let is_offset_tagged = bill.is_aa || bill.aa_of_bill_id.is_some();
        rows.push(LedgerRow {
            bill_id: bill.id,
            happened_at: bill.happened_at.format(TIME_FMT).to_string(),
            record_type: if bill.refund_of_bill_id.is_some() {
                "退款".into()
            } else if !refund_status.is_empty() {
                expense_record_type(is_installment, !incoming && is_offset_tagged, refund_status)
            } else if incoming {
                if is_offset_tagged {
                    "收入(抵扣)".into()
                } else {
                    "收入".into()
                }
            } else if investment_fee_bill_ids.contains(&bill.id) {
                "支出 · 定投手续费（自动）".into()
            } else if transfer_fee_bill_ids.contains(&bill.id) {
                "支出 · 转账手续费（自动）".into()
            } else if installment_fee_bill_ids.contains(&bill.id) {
                "支出 · 分期费用（自动）".into()
            } else {
                expense_record_type(is_installment, is_offset_tagged, "")
            },
            account_name,
            account_group,
            account_leaf,
            subject: crypto::decrypt_string(dek, &bill.category),
            subject_group: String::new(),
            subject_leaf: String::new(),
            note: crypto::decrypt_string(dek, &bill.note),
            amount: format!(
                "{}{}",
                if incoming { "+" } else { "-" },
                currency::format(amount, bill_currency)
            ),
            aa_net_amount,
            aa_net_class,
            money_class: if incoming {
                "text-green-600"
            } else {
                "text-red-600"
            }
            .into(),
            edit_url: if automatic_fee
                || bill.refund_of_bill_id.is_some()
                || (refunds.status(dek, &bill) == "已退款"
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
            } else if refunds.has_offset_children(bill.id) {
                "确认删除这条抵扣母账单？已关联的抵扣子账单会保留并恢复为普通账单。".into()
            } else {
                "确认删除这条账单？".into()
            },
            sort_key: bill.happened_at,
            bill_kind: bill.kind,
            amount_cents: converted,
            is_expense: !incoming,
            is_aa: bill.is_aa,
            aa_of_bill_id: bill.aa_of_bill_id,
            refund_of_bill_id: bill.refund_of_bill_id,
            aa_parent: None,
            aa_children: Vec::new(),
            aa_children_summary: String::new(),
            aa_group_url: String::new(),
        });
    }
    let mut aa_parent_labels: HashMap<i64, String> = HashMap::new();
    let mut aa_children_map: HashMap<i64, Vec<(NaiveDateTime, i64, String)>> = HashMap::new();
    for row in &rows {
        if row.bill_id > 0 {
            let short = if row.note.is_empty() {
                row.subject.as_str()
            } else {
                row.note.as_str()
            };
            aa_parent_labels.insert(row.bill_id, format!("{short} {}", row.amount));
        }
        if let Some(parent_id) = row.aa_of_bill_id.or(row.refund_of_bill_id) {
            let short = if row.note.is_empty() {
                row.account_name.as_str()
            } else {
                row.note.as_str()
            };
            aa_children_map.entry(parent_id).or_default().push((
                row.sort_key,
                row.bill_id,
                format!("{short} {}", row.amount),
            ));
        }
    }
    for children in aa_children_map.values_mut() {
        children.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
    }
    for row in &mut rows {
        if let Some(parent_id) = row.aa_of_bill_id.or(row.refund_of_bill_id) {
            if let Some(label) = aa_parent_labels.get(&parent_id) {
                row.aa_parent = Some(AaLinkView {
                    bill_id: parent_id,
                    label: label.clone(),
                    url: String::new(),
                    is_hash: false,
                });
            }
        }
        if let Some(children) = aa_children_map.get(&row.bill_id) {
            row.aa_children_summary = children
                .iter()
                .map(|(_, _, label)| label.as_str())
                .collect::<Vec<_>>()
                .join("；");
            row.aa_children = children
                .iter()
                .map(|(_, child_id, label)| AaLinkView {
                    bill_id: *child_id,
                    label: label.clone(),
                    url: String::new(),
                    is_hash: false,
                })
                .collect();
        }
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
        let from_name = account_names
            .get(&transfer.from_account_id)
            .cloned()
            .unwrap_or_else(|| "已删除账户".into());
        let to_name = account_names
            .get(&transfer.to_account_id)
            .cloned()
            .unwrap_or_else(|| "已删除账户".into());
        let (account_group, account_leaf) = split_account_display(&from_name);
        let (subject_group, subject_leaf) = split_account_display(&to_name);
        let mut note = crypto::decrypt_string(dek, &transfer.note);
        if fee_amount > 0 || fee_rate > 0 {
            if !note.is_empty() {
                note.push_str(" · ");
            }
            note.push_str(&format!(
                "手续费 {}（费率 {}%）",
                currency::format(fee_amount, from_currency),
                super::fees::format_rate(fee_rate)
            ));
        }
        let is_topup = transfer.kind == "topup";
        rows.push(LedgerRow {
            bill_id: 0,
            happened_at: transfer.happened_at.format(TIME_FMT).to_string(),
            record_type: if is_topup { "充值" } else { "转账" }.into(),
            account_name: from_name,
            account_group,
            account_leaf,
            subject: to_name,
            subject_group,
            subject_leaf,
            note,
            amount: if from_currency == to_currency && amount == to_amount {
                currency::format(amount, from_currency)
            } else {
                format!(
                    "{} → {}",
                    currency::format(amount, from_currency),
                    currency::format(to_amount, to_currency)
                )
            },
            aa_net_amount: String::new(),
            aa_net_class: String::new(),
            money_class: "text-blue-600".into(),
            edit_url: format!("/transfers/{}/edit", transfer.id),
            share_url: String::new(),
            refund_url: String::new(),
            detail_url: String::new(),
            delete_action: format!("/transfers/{}/delete", transfer.id),
            delete_confirm: if is_topup {
                "确认删除这条充值记录？".into()
            } else if investment_transfer_ids.contains(&transfer.id) {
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
            is_aa: false,
            aa_of_bill_id: None,
            refund_of_bill_id: None,
            aa_parent: None,
            aa_children: Vec::new(),
            aa_children_summary: String::new(),
            aa_group_url: String::new(),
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
        let account_name = account_names
            .get(&record.account_id)
            .cloned()
            .unwrap_or_else(|| "已删除账户".into());
        let (account_group, account_leaf) = split_account_display(&account_name);
        rows.push(LedgerRow {
            bill_id: 0,
            happened_at: record.happened_at.format(TIME_FMT).to_string(),
            record_type: debt_kind_label(&record.kind).into(),
            account_name,
            account_group,
            account_leaf,
            subject: person_names
                .get(&record.person_id)
                .cloned()
                .unwrap_or_else(|| "已删除对象".into()),
            subject_group: String::new(),
            subject_leaf: String::new(),
            note: crypto::decrypt_string(dek, &record.note),
            amount: format!(
                "{}{}",
                if incoming { "+" } else { "-" },
                currency::format(amount, record_currency)
            ),
            aa_net_amount: String::new(),
            aa_net_class: String::new(),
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
            is_aa: false,
            aa_of_bill_id: None,
            refund_of_bill_id: None,
            aa_parent: None,
            aa_children: Vec::new(),
            aa_children_summary: String::new(),
            aa_group_url: String::new(),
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
        let account_name = account_names
            .get(&adjustment.account_id)
            .cloned()
            .unwrap_or_else(|| "已删除账户".into());
        let (account_group, account_leaf) = split_account_display(&account_name);
        rows.push(LedgerRow {
            bill_id: 0,
            happened_at: adjustment.happened_at.format(TIME_FMT).to_string(),
            record_type: "余额调整".into(),
            account_name,
            account_group,
            account_leaf,
            subject: "强制设置余额".into(),
            subject_group: String::new(),
            subject_leaf: String::new(),
            note: format!(
                "{} → {}",
                currency::format(from_balance, adjustment_currency),
                currency::format(to_balance, adjustment_currency)
            ),
            amount: currency::format(to_balance, adjustment_currency),
            aa_net_amount: String::new(),
            aa_net_class: String::new(),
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
            is_aa: false,
            aa_of_bill_id: None,
            refund_of_bill_id: None,
            aa_parent: None,
            aa_children: Vec::new(),
            aa_children_summary: String::new(),
            aa_group_url: String::new(),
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
    let all_rows = ledger_rows(state, dek, time_zone, false, None).await?;
    let group_members = filter.group_members(&all_rows);
    let rows = all_rows
        .into_iter()
        .filter(|row| filter.matches(row, &group_members))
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
    let group_members = filter.group_members(&all_records);
    all_records.retain(|row| filter.matches(row, &group_members));
    let total_records = all_records.len();
    let pagination = super::pagination(total_records, query.page, query.per_page);
    let page_by_bill_id: HashMap<i64, usize> = all_records
        .iter()
        .enumerate()
        .filter(|(_, row)| row.bill_id > 0)
        .map(|(index, row)| (row.bill_id, index / pagination.per_page + 1))
        .collect();
    let base_action = if private_mode {
        "/privacy/bills"
    } else if advanced_search {
        "/bills/search"
    } else {
        "/bills"
    };
    let encode_param = |value: &str| {
        let mut out = String::with_capacity(value.len());
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                out.push(byte as char);
            } else {
                use std::fmt::Write;
                let _ = write!(out, "%{byte:02X}");
            }
        }
        out
    };
    let build_query_url = |params: &[(&str, &str)], hash_id: Option<i64>| {
        let mut url = base_action.to_string();
        let mut first = true;
        for (key, value) in params {
            if value.is_empty() {
                continue;
            }
            url.push(if first { '?' } else { '&' });
            first = false;
            url.push_str(key);
            url.push('=');
            url.push_str(&encode_param(value));
        }
        if let Some(id) = hash_id {
            url.push_str(&format!("#bill-{id}"));
        }
        url
    };
    let aa_only_param = if filter.aa_only { "true" } else { "" };
    let aa_group_param = if filter.aa_group > 0 {
        filter.aa_group.to_string()
    } else {
        String::new()
    };
    let per_page_str = pagination.per_page.to_string();
    let resolve_link = |link: &mut AaLinkView, group_id: i64| {
        let target_id = link.bill_id;
        if page_by_bill_id.get(&target_id) == Some(&pagination.page) {
            link.url = format!("#bill-{target_id}");
            link.is_hash = true;
        } else if let Some(&target_page) = page_by_bill_id.get(&target_id) {
            let page_str = target_page.to_string();
            link.url = build_query_url(
                &[
                    ("page", &page_str),
                    ("per_page", &per_page_str),
                    ("mode", &query.mode),
                    ("start_date", &query.start_date),
                    ("end_date", &query.end_date),
                    ("flow_kind", &query.flow_kind),
                    ("category", &query.category),
                    ("min_income", &query.min_income),
                    ("max_income", &query.max_income),
                    ("min_expense", &query.min_expense),
                    ("max_expense", &query.max_expense),
                    ("keyword", &query.keyword),
                    ("aa_only", aa_only_param),
                    ("aa_group", &aa_group_param),
                    ("time_zone", &query.time_zone),
                ],
                Some(target_id),
            );
            link.is_hash = false;
        } else {
            let group_str = group_id.to_string();
            link.url = build_query_url(
                &[("aa_group", &group_str), ("time_zone", &query.time_zone)],
                Some(target_id),
            );
            link.is_hash = false;
        }
    };
    let mut records = all_records
        .into_iter()
        .skip(pagination.start)
        .take(pagination.per_page)
        .collect::<Vec<_>>();
    for row in &mut records {
        if let Some(parent) = row.aa_parent.as_mut() {
            let group_id = parent.bill_id;
            resolve_link(parent, group_id);
            let group_str = group_id.to_string();
            row.aa_group_url = build_query_url(
                &[("aa_group", &group_str), ("time_zone", &query.time_zone)],
                None,
            );
        }
        if !row.aa_children.is_empty() {
            let group_id = row.bill_id;
            for child in &mut row.aa_children {
                resolve_link(child, group_id);
            }
            let group_str = group_id.to_string();
            row.aa_group_url = build_query_url(
                &[("aa_group", &group_str), ("time_zone", &query.time_zone)],
                None,
            );
        }
    }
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
        aa_only: filter.aa_only,
        aa_group: filter.aa_group,
        has_filters,
        search_categories,
        per_page: pagination.per_page,
        total_records,
        pagination: super::pagination_view(
            &pagination,
            total_records,
            base_action,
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
                ("aa_only", aa_only_param.into()),
                ("aa_group", aa_group_param),
                ("time_zone", query.time_zone.clone()),
            ]
            .into_iter()
            .filter(|(_, value)| !value.is_empty()),
        ),
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub(crate) async fn unlink_aa_incomes_on<C: ConnectionTrait>(
    db: &C,
    expense_bill_id: i64,
) -> HandlerResult<()> {
    bill::Entity::update_many()
        .col_expr(bill::Column::AaOfBillId, Expr::value(Option::<i64>::None))
        .filter(bill::Column::AaOfBillId.eq(expense_bill_id))
        .exec(db)
        .await
        .map_err(err500)?;
    Ok(())
}

async fn validate_offset_parent_on<C: ConnectionTrait>(
    db: &C,
    dek: &crypto::Dek,
    parent_bill_id: i64,
    child_kind: &str,
    is_private: bool,
) -> HandlerResult<()> {
    let expected_parent_kind = if child_kind == "income" {
        "expense"
    } else {
        "income"
    };
    let target = bill::Entity::find_by_id(parent_bill_id)
        .one(db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("关联的抵扣母账单不存在"))?;
    if target.kind != expected_parent_kind
        || !target.is_aa
        || target.refund_of_bill_id.is_some()
        || target.aa_of_bill_id.is_some()
    {
        return Err(bad_request("只能关联到已标注为抵扣的反向母账单"));
    }
    if target.is_private != is_private {
        return Err(bad_request("普通账单与隐私账单不能互相建立抵扣关联"));
    }
    if target.kind == "expense" && super::refunds::is_fully_refunded_on(db, dek, &target).await? {
        return Err(bad_request("全额退款的支出账单不允许作为抵扣母账单"));
    }
    Ok(())
}

async fn sync_offset_children_on<C: ConnectionTrait>(
    db: &C,
    dek: &crypto::Dek,
    parent_bill_id: i64,
    parent_kind: &str,
    is_private: bool,
    selected_child_ids: &[i64],
) -> HandlerResult<()> {
    let expected_child_kind = if parent_kind == "expense" {
        "income"
    } else {
        "expense"
    };
    let selected: HashSet<i64> = selected_child_ids.iter().copied().collect();
    if selected.contains(&parent_bill_id) {
        return Err(bad_request("账单不能关联到自身"));
    }
    for &child_id in selected_child_ids {
        let child = bill::Entity::find_by_id(child_id)
            .one(db)
            .await
            .map_err(err500)?
            .ok_or_else(|| bad_request("所选抵扣子账单不存在"))?;
        if child.kind != expected_child_kind || child.refund_of_bill_id.is_some() || child.is_aa {
            return Err(bad_request("只能勾选未设为母账单的反向账单作为抵扣子账单"));
        }
        if child.is_private != is_private {
            return Err(bad_request("普通账单与隐私账单不能互相建立抵扣关联"));
        }
        if child.kind == "expense" && super::refunds::is_fully_refunded_on(db, dek, &child).await? {
            return Err(bad_request("全额退款的支出账单不允许用于抵扣"));
        }
        if let Some(other_id) = child.aa_of_bill_id {
            if other_id != parent_bill_id {
                return Err(bad_request(
                    "所选账单已关联到其他抵扣母账单，请先解除原关联",
                ));
            }
        }
    }
    let existing = bill::Entity::find()
        .filter(bill::Column::AaOfBillId.eq(parent_bill_id))
        .all(db)
        .await
        .map_err(err500)?;
    for item in existing {
        if !selected.contains(&item.id) {
            let mut active = item.into_active_model();
            active.aa_of_bill_id = Set(None);
            active.update(db).await.map_err(err500)?;
        }
    }
    if !selected_child_ids.is_empty() {
        bill::Entity::update_many()
            .col_expr(bill::Column::AaOfBillId, Expr::value(Some(parent_bill_id)))
            .filter(bill::Column::Id.is_in(selected_child_ids.iter().copied()))
            .exec(db)
            .await
            .map_err(err500)?;
    }
    Ok(())
}

fn format_offset_parent_label(
    kind: &str,
    happened_at: NaiveDateTime,
    account_name: &str,
    category: &str,
    amount_text: &str,
    note: &str,
) -> String {
    let date = happened_at.format("%Y-%m-%d");
    let sign = if kind == "income" { "+" } else { "-" };
    if note.is_empty() {
        format!("{date} · {account_name} · {category} · {sign}{amount_text}")
    } else {
        format!("{date} · {account_name} · {category} · {sign}{amount_text} · {note}")
    }
}

async fn load_aa_options(
    state: &AppState,
    dek: &crypto::Dek,
    is_private: bool,
    editing_parent_id: Option<i64>,
    selected_parent_id: Option<i64>,
    exclude_bill_id: Option<i64>,
) -> HandlerResult<(Vec<AaIncomeOption>, Vec<AaExpenseOption>)> {
    let accounts = account::Entity::find()
        .all(&state.db)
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
        .map(|a| (a.id, a.currency.clone()))
        .collect();
    let default_currency = currency::default_currency(state).await.map_err(err500)?;
    let all_bills = bill::Entity::find()
        .filter(bill::Column::IsPrivate.eq(is_private))
        .order_by_desc(bill::Column::HappenedAt)
        .order_by_desc(bill::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let refunds = super::refunds::RefundTotals::new(dek, &all_bills);
    let mut child_options = Vec::new();
    let mut parent_options = Vec::new();
    for item in all_bills {
        if exclude_bill_id == Some(item.id) || item.refund_of_bill_id.is_some() {
            continue;
        }
        let is_expense = item.kind == "expense";
        let refund_status = if is_expense {
            refunds.status(dek, &item)
        } else {
            ""
        };
        if refund_status == "已退款" {
            continue;
        }
        let account_name = account_names
            .get(&item.account_id)
            .cloned()
            .unwrap_or_else(|| "已删除账户".into());
        let bill_currency = account_currencies
            .get(&item.account_id)
            .map(String::as_str)
            .unwrap_or(&default_currency);
        let raw_cents = crypto::decrypt_cents(dek, &item.amount);
        let effective_cents = if is_expense && refund_status == "部分退款" {
            refunds
                .same_currency_net(dek, &item, &account_currencies, &default_currency)
                .unwrap_or(raw_cents)
        } else {
            raw_cents
        };
        let amount_text = currency::format(effective_cents, bill_currency);
        let raw_text = currency::format(raw_cents, bill_currency);
        let category = crypto::decrypt_string(dek, &item.category);
        let note = crypto::decrypt_string(dek, &item.note);
        if item.is_aa && item.aa_of_bill_id.is_none() {
            parent_options.push(AaExpenseOption {
                id: item.id,
                kind: item.kind.clone(),
                label: format_offset_parent_label(
                    &item.kind,
                    item.happened_at,
                    &account_name,
                    &category,
                    &amount_text,
                    &note,
                ),
                selected: selected_parent_id == Some(item.id),
            });
        } else {
            let linked_here =
                editing_parent_id.is_some() && item.aa_of_bill_id == editing_parent_id;
            if linked_here || item.aa_of_bill_id.is_none() {
                let sign = if item.kind == "income" { "+" } else { "-" };
                let display_amount = if is_expense && refund_status == "部分退款" {
                    format!("{sign}{amount_text}（原 {sign}{raw_text}）")
                } else {
                    format!("{sign}{amount_text}")
                };
                child_options.push(AaIncomeOption {
                    id: item.id,
                    kind: item.kind,
                    happened_at: item.happened_at.format(TIME_FMT).to_string(),
                    account_name,
                    category,
                    note,
                    amount: display_amount,
                    checked: linked_here,
                });
            }
        }
    }
    child_options.sort_by(|a, b| b.checked.cmp(&a.checked));
    Ok((child_options, parent_options))
}

fn push_unique_capped(
    target: &mut Vec<String>,
    seen: &mut HashSet<String>,
    value: &str,
    max: usize,
) {
    let trimmed = value.trim();
    if trimmed.is_empty() || target.len() >= max {
        return;
    }
    if seen.insert(trimmed.to_string()) {
        target.push(trimmed.to_string());
    }
}

fn strip_parens(text: &str) -> &str {
    let trimmed = text.trim();
    if let Some(inner) = trimmed.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        return inner.trim();
    }
    if let Some(inner) = trimmed
        .strip_prefix('（')
        .and_then(|s| s.strip_suffix('）'))
    {
        return inner.trim();
    }
    trimmed
}

fn split_station_pair(text: &str) -> Option<(&str, &str)> {
    for sep in [" - ", " — ", " -> ", " → ", "—", "→", "-"] {
        if let Some((a, b)) = text.split_once(sep) {
            let a = a.trim();
            let b = b.trim();
            if !a.is_empty() && !b.is_empty() {
                return Some((a, b));
            }
        }
    }
    None
}

fn collect_transit_note_suggestion(
    note: &str,
    bus_lines: &mut Vec<String>,
    bus_seen: &mut HashSet<String>,
    subway_stations: &mut Vec<String>,
    subway_seen: &mut HashSet<String>,
    rail_stations: &mut Vec<String>,
    rail_seen: &mut HashSet<String>,
) {
    let trimmed = note.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Some(rest) = trimmed.strip_prefix("公交") {
        push_unique_capped(bus_lines, bus_seen, strip_parens(rest), 30);
    } else if let Some(rest) = trimmed.strip_prefix("地铁") {
        let inner = strip_parens(rest);
        if let Some((a, b)) = split_station_pair(inner) {
            push_unique_capped(subway_stations, subway_seen, a, 40);
            push_unique_capped(subway_stations, subway_seen, b, 40);
        } else {
            push_unique_capped(subway_stations, subway_seen, inner, 40);
        }
    } else if let Some(rest) = trimmed.strip_prefix("城际铁路") {
        let inner = strip_parens(rest);
        if let Some((a, b)) = split_station_pair(inner) {
            push_unique_capped(rail_stations, rail_seen, a, 40);
            push_unique_capped(rail_stations, rail_seen, b, 40);
        } else {
            push_unique_capped(rail_stations, rail_seen, inner, 40);
        }
    } else if let Some((a, b)) = split_station_pair(trimmed) {
        push_unique_capped(subway_stations, subway_seen, a, 40);
        push_unique_capped(subway_stations, subway_seen, b, 40);
    }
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
    let transit_account_ids: HashSet<i64> = accounts
        .iter()
        .filter(|a| a.kind == "stored_value" && a.is_transit_card)
        .map(|a| a.id)
        .collect();
    let mut transit_bus_lines = Vec::new();
    let mut transit_bus_seen = HashSet::new();
    let mut transit_subway_stations = Vec::new();
    let mut transit_subway_seen = HashSet::new();
    let mut transit_rail_stations = Vec::new();
    let mut transit_rail_seen = HashSet::new();
    for item in bill::Entity::find()
        .filter(bill::Column::IsPrivate.eq(false))
        .filter(bill::Column::RefundOfBillId.is_null())
        .filter(bill::Column::AaOfBillId.is_null())
        .order_by_desc(bill::Column::HappenedAt)
        .order_by_desc(bill::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?
    {
        let recent = item.happened_at >= recent_cutoff;
        add_usage(&mut account_usage, item.account_id, recent);
        if item.kind == "expense" && transit_account_ids.contains(&item.account_id) {
            let note = crypto::decrypt_string(&dek, &item.note);
            collect_transit_note_suggestion(
                &note,
                &mut transit_bus_lines,
                &mut transit_bus_seen,
                &mut transit_subway_stations,
                &mut transit_subway_seen,
                &mut transit_rail_stations,
                &mut transit_rail_seen,
            );
        }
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
    let stored_value_accounts: Vec<AccountOption> = accounts
        .iter()
        .filter(|a| a.kind == "stored_value")
        .cloned()
        .collect();
    let quick_topup_to_accounts: Vec<AccountOption> =
        stored_value_accounts.iter().take(6).cloned().collect();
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
    let (aa_income_options, aa_expense_options) =
        load_aa_options(&state, &dek, false, None, None, None).await?;
    let html = QuickEntryPageTemplate {
        accounts,
        quick_bill_accounts,
        stored_value_accounts,
        quick_topup_to_accounts,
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
        aa_income_options,
        aa_expense_options,
        transit_bus_lines,
        transit_subway_stations,
        transit_rail_stations,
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
    Form(fields): Form<Vec<(String, String)>>,
) -> HandlerResult<Response> {
    let _balance_guard = state.balance_writes.lock().await;
    let form = BillFormData::from_fields(fields)?;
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
    ensure_transit_card_category(&account, &parsed.kind, &parsed.category)?;
    super::accounts::ensure_balance_delta(
        &state,
        &dek,
        parsed.account_id,
        signed_amount(&parsed.kind, parsed.amount)?,
    )
    .await?;
    let transaction = state.db.begin().await.map_err(err500)?;
    if let Some(target_id) = parsed.aa_of_bill_id {
        validate_offset_parent_on(
            &transaction,
            &dek,
            target_id,
            &parsed.kind,
            parsed.is_private,
        )
        .await?;
    }
    let created_bill = bill::ActiveModel {
        account_id: Set(parsed.account_id),
        kind: Set(parsed.kind.clone()),
        amount: Set(crypto::encrypt_cents(&dek, parsed.amount)),
        category: Set(crypto::encrypt(&dek, parsed.category.as_bytes())),
        category_id: Set(Some(category.id)),
        is_food: Set(category.is_food),
        is_private: Set(parsed.is_private),
        is_aa: Set(parsed.is_aa),
        aa_of_bill_id: Set(parsed.aa_of_bill_id),
        note: Set(crypto::encrypt(&dek, parsed.note.as_bytes())),
        happened_at: Set(parsed.happened_at),
        created_at: Set(chrono::Utc::now()),
        ..Default::default()
    }
    .insert(&transaction)
    .await
    .map_err(err500)?;
    if parsed.is_aa && !parsed.aa_income_ids.is_empty() {
        sync_offset_children_on(
            &transaction,
            &dek,
            created_bill.id,
            &parsed.kind,
            parsed.is_private,
            &parsed.aa_income_ids,
        )
        .await?;
    }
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
        let detail = account_detail::Entity::find_by_id(account.id)
            .one(&state.db)
            .await
            .map_err(err500)?;
        let account_label = account_display_name(&dek, &account, detail.as_ref());
        let amount_text = currency::format(parsed.amount, &account.currency);
        let aa_expense_option = if !parsed.is_private && parsed.is_aa {
            Some(AaExpenseOption {
                id: created_bill.id,
                kind: parsed.kind.clone(),
                label: format_offset_parent_label(
                    &parsed.kind,
                    parsed.happened_at,
                    &account_label,
                    &parsed.category,
                    &amount_text,
                    &parsed.note,
                ),
                selected: false,
            })
        } else {
            None
        };
        let aa_income_option =
            if !parsed.is_private && !parsed.is_aa && parsed.aa_of_bill_id.is_none() {
                let sign = if parsed.kind == "income" { "+" } else { "-" };
                Some(AaIncomeOption {
                    id: created_bill.id,
                    kind: parsed.kind,
                    happened_at: parsed.happened_at.format(TIME_FMT).to_string(),
                    account_name: account_label,
                    category: parsed.category,
                    note: parsed.note,
                    amount: format!("{sign}{amount_text}"),
                    checked: false,
                })
            } else {
                None
            };
        Ok(Json(BillCreateResponse {
            ok: true,
            message: "收支已记录".into(),
            redirect,
            count: 1,
            aa_expense_option,
            aa_income_option,
            linked_aa_income_ids: parsed.aa_income_ids,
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
            ..Default::default()
        })?;
        super::validate_occurred_at_with_lock(parsed.happened_at, lock_days)?;
        let Some(target_account) = accounts.get(&parsed.account_id) else {
            return Err(bad_request("批量记录中包含不存在的账户"));
        };
        ensure_transit_card_category(target_account, &parsed.kind, &parsed.category)?;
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
        aa_expense_option: None,
        aa_income_option: None,
        linked_aa_income_ids: Vec::new(),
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

pub async fn detail(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(time_zone): Extension<super::ClientTimeZone>,
    Extension(crate::privacy::PrivacyAccess(unlocked)): Extension<crate::privacy::PrivacyAccess>,
    Path(id): Path<i64>,
) -> HandlerResult<Html<String>> {
    let b = bill::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or((StatusCode::NOT_FOUND, "账单不存在".into()))?;
    require_bill_access(&b, unlocked)?;

    let accounts = account::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?;
    let details: HashMap<i64, account_detail::Model> = account_detail::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|d| (d.account_id, d))
        .collect();
    let account_names = account_display_names(&dek, &accounts, &details);
    let account_currencies: HashMap<i64, String> = accounts
        .iter()
        .map(|a| (a.id, a.currency.clone()))
        .collect();
    let default_currency = currency::default_currency(&state).await.map_err(err500)?;
    let bill_currency = account_currencies
        .get(&b.account_id)
        .cloned()
        .unwrap_or_else(|| default_currency.clone());
    let account_name = account_names
        .get(&b.account_id)
        .cloned()
        .unwrap_or_else(|| "已删除账户".into());
    let account_id = account_names
        .contains_key(&b.account_id)
        .then_some(b.account_id)
        .unwrap_or(0);

    let is_transfer_fee = transfer::Entity::find()
        .filter(transfer::Column::FeeBillId.eq(b.id))
        .one(&state.db)
        .await
        .map_err(err500)?
        .is_some();
    let is_investment_fee = investment_execution::Entity::find()
        .filter(investment_execution::Column::FeeBillId.eq(b.id))
        .one(&state.db)
        .await
        .map_err(err500)?
        .is_some();
    let is_installment_fee = installment_item::Entity::find()
        .filter(installment_item::Column::ChargeBillId.eq(b.id))
        .one(&state.db)
        .await
        .map_err(err500)?
        .is_some();
    let automatic_fee = is_transfer_fee || is_investment_fee || is_installment_fee;
    let plan = installment_plan::Entity::find()
        .filter(installment_plan::Column::BillId.eq(b.id))
        .one(&state.db)
        .await
        .map_err(err500)?;

    let refund_children_models = bill::Entity::find()
        .filter(bill::Column::RefundOfBillId.eq(b.id))
        .order_by_desc(bill::Column::HappenedAt)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let refund_parent_model = match b.refund_of_bill_id {
        Some(orig_id) => bill::Entity::find_by_id(orig_id)
            .one(&state.db)
            .await
            .map_err(err500)?
            .filter(|item| !item.is_private || unlocked),
        None => None,
    };
    let aa_children_models = if b.is_aa {
        bill::Entity::find()
            .filter(bill::Column::AaOfBillId.eq(b.id))
            .order_by_desc(bill::Column::HappenedAt)
            .all(&state.db)
            .await
            .map_err(err500)?
            .into_iter()
            .filter(|item| !item.is_private || unlocked)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let aa_parent_model = match b.aa_of_bill_id {
        Some(parent_id) => bill::Entity::find_by_id(parent_id)
            .one(&state.db)
            .await
            .map_err(err500)?
            .filter(|item| !item.is_private || unlocked),
        None => None,
    };

    let aa_parent_siblings = match b.aa_of_bill_id {
        Some(parent_id) => bill::Entity::find()
            .filter(bill::Column::AaOfBillId.eq(parent_id))
            .filter(bill::Column::Id.ne(b.id))
            .all(&state.db)
            .await
            .map_err(err500)?,
        None => Vec::new(),
    };
    let mut related_expense_ids: Vec<i64> = aa_children_models
        .iter()
        .chain(aa_parent_siblings.iter())
        .chain(aa_parent_model.iter())
        .filter(|item| item.kind == "expense")
        .map(|item| item.id)
        .collect();
    related_expense_ids.sort_unstable();
    related_expense_ids.dedup();
    let aa_child_refunds = if related_expense_ids.is_empty() {
        Vec::new()
    } else {
        bill::Entity::find()
            .filter(bill::Column::RefundOfBillId.is_in(related_expense_ids))
            .all(&state.db)
            .await
            .map_err(err500)?
    };
    let refunds = super::refunds::RefundTotals::new(
        &dek,
        std::iter::once(&b)
            .chain(refund_children_models.iter())
            .chain(aa_children_models.iter())
            .chain(aa_parent_model.iter())
            .chain(aa_parent_siblings.iter())
            .chain(aa_child_refunds.iter()),
    );
    let incoming = b.kind == "income";
    let amount_cents = crypto::decrypt_cents(&dek, &b.amount);
    let refund_status = refunds.status(&dek, &b);
    let refunded_cents: i64 = refund_children_models
        .iter()
        .map(|item| crypto::decrypt_cents(&dek, &item.amount))
        .sum();
    let refund_summary = if refunded_cents > 0 {
        let remain = amount_cents.saturating_sub(refunded_cents);
        format!(
            "已退款 {} · 剩余 {}",
            currency::format(refunded_cents, &bill_currency),
            currency::format(remain, &bill_currency)
        )
    } else {
        String::new()
    };

    let (aa_net_amount, aa_net_class, detail_flow) = if refunds.is_offset_or_refund_participant(&b)
    {
        let (flow, net_currency) =
            match refunds.same_currency_effective_flow(&b, &account_currencies, &bill_currency) {
                Some(flow) => (flow, bill_currency.as_str()),
                None => {
                    let mut needed = HashSet::new();
                    needed.insert(bill_currency.clone());
                    for rel in aa_children_models
                        .iter()
                        .chain(aa_parent_model.iter())
                        .chain(aa_parent_siblings.iter())
                    {
                        if let Some(code) = account_currencies.get(&rel.account_id) {
                            needed.insert(code.clone());
                        }
                    }
                    let flow = if let Ok(rates) =
                        currency::RateTable::load(&state, needed, &bill_currency, time_zone.today())
                            .await
                    {
                        refunds
                            .converted_effective_flow(
                                &b,
                                &account_currencies,
                                &bill_currency,
                                &rates,
                            )
                            .unwrap_or_else(|_| refunds.effective_flow(&b))
                    } else {
                        refunds.effective_flow(&b)
                    };
                    (flow, bill_currency.as_str())
                }
            };
        let (text, cls) = format_effective_display(flow, net_currency);
        (text, cls, flow)
    } else {
        (String::new(), String::new(), None)
    };
    let aa_net_label = if b.refund_of_bill_id.is_some() {
        "已抵扣至原支出"
    } else if detail_flow.is_none() && b.aa_of_bill_id.is_some() {
        "已抵扣至母账单"
    } else if detail_flow.is_none() && !aa_children_models.is_empty() {
        "已全额抵扣"
    } else if detail_flow.is_none() {
        "已全额退款"
    } else if let Some(flow) = detail_flow {
        match (incoming, flow.kind) {
            (false, super::refunds::EffectiveKind::Income) => "抵扣后净收入",
            (true, super::refunds::EffectiveKind::Expense) => "抵扣后净支出",
            (true, super::refunds::EffectiveKind::Income) => "抵扣后净入账",
            (false, super::refunds::EffectiveKind::Expense) => {
                if !aa_children_models.is_empty() || b.aa_of_bill_id.is_some() {
                    "抵扣后自付"
                } else {
                    "退款后净支出"
                }
            }
        }
    } else {
        ""
    }
    .to_string();

    let is_offset_tagged = b.is_aa || b.aa_of_bill_id.is_some();
    let record_type = if b.refund_of_bill_id.is_some() {
        "退款".into()
    } else if !refund_status.is_empty() {
        expense_record_type(plan.is_some(), !incoming && is_offset_tagged, refund_status)
    } else if incoming {
        if is_offset_tagged {
            "收入(抵扣)".into()
        } else {
            "收入".into()
        }
    } else if is_investment_fee {
        "支出 · 定投手续费（自动）".into()
    } else if is_transfer_fee {
        "支出 · 转账手续费（自动）".into()
    } else if is_installment_fee {
        "支出 · 分期费用（自动）".into()
    } else {
        expense_record_type(plan.is_some(), is_offset_tagged, "")
    };

    let to_related = |item: &bill::Model| -> BillRelatedItem {
        let item_incoming = item.kind == "income";
        let item_amount = crypto::decrypt_cents(&dek, &item.amount);
        let item_currency = account_currencies
            .get(&item.account_id)
            .map(String::as_str)
            .unwrap_or(&default_currency);
        let item_note = crypto::decrypt_string(&dek, &item.note);
        let item_cat = crypto::decrypt_string(&dek, &item.category);
        BillRelatedItem {
            id: item.id,
            title: if item_note.is_empty() {
                item_cat
            } else {
                item_note
            },
            happened_at: item.happened_at.format(TIME_FMT).to_string(),
            account_name: account_names
                .get(&item.account_id)
                .cloned()
                .unwrap_or_else(|| "已删除账户".into()),
            amount: format!(
                "{}{}",
                if item_incoming { "+" } else { "-" },
                currency::format(item_amount, item_currency)
            ),
            money_class: if item_incoming {
                "text-green-600"
            } else {
                "text-red-600"
            }
            .into(),
        }
    };

    let aa_splits = if !b.is_private {
        let mut split_ids_seen = HashSet::new();
        let mut links = Vec::new();
        let mut target_ids = vec![b.id];
        if let Some(parent_id) = b.aa_of_bill_id {
            target_ids.push(parent_id);
        }
        for target_id in target_ids {
            let pattern = format!(",{target_id},");
            let found = aa_split::Entity::find()
                .filter(aa_split::Column::SourceBillIds.contains(&pattern))
                .order_by_desc(aa_split::Column::Id)
                .all(&state.db)
                .await
                .map_err(err500)?;
            for split in found {
                if split_ids_seen.insert(split.id) {
                    let title = crypto::decrypt(&dek, &split.payload)
                        .and_then(|bytes| serde_json::from_slice::<SplitTitlePayload>(&bytes).ok())
                        .map(|p| p.title)
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or_else(|| format!("AA 结算单 #{}", split.id));
                    links.push(BillAaSplitLink {
                        id: split.id,
                        title,
                    });
                }
            }
        }
        links
    } else {
        Vec::new()
    };

    let base_list_url = if b.is_private {
        "/privacy/bills"
    } else {
        "/bills"
    };
    let aa_group_url = if let Some(parent_id) = b.aa_of_bill_id.or(b.refund_of_bill_id) {
        format!("{base_list_url}?aa_group={parent_id}")
    } else if !aa_children_models.is_empty() || !refund_children_models.is_empty() {
        format!("{base_list_url}?aa_group={}", b.id)
    } else {
        String::new()
    };

    let edit_url = if automatic_fee
        || b.refund_of_bill_id.is_some()
        || (refund_status == "已退款" && plan.is_none())
    {
        String::new()
    } else {
        format!("/bills/{}/edit", b.id)
    };
    let refund_url = if !incoming && refund_status != "已退款" {
        format!("/bills/{}/refund", b.id)
    } else {
        String::new()
    };
    let share_url = if b.is_private {
        String::new()
    } else {
        format!("/bills/{}/share", b.id)
    };
    let aa_new_url = if !b.is_private && !incoming && b.refund_of_bill_id.is_none() {
        format!("/aa/new?bill_ids={}", b.id)
    } else {
        String::new()
    };
    let delete_action = if automatic_fee || (!refund_children_models.is_empty() && plan.is_some()) {
        String::new()
    } else {
        format!("/bills/{}/delete", b.id)
    };
    let delete_confirm = if !refund_children_models.is_empty() {
        "确认删除这条账单及其全部退款流水？账户余额将按净影响回滚。".into()
    } else if !aa_children_models.is_empty() {
        "确认删除这条抵扣母账单？已关联的抵扣子账单会保留并恢复为普通账单。".into()
    } else {
        "确认删除这条账单？".into()
    };

    let html = BillDetailTemplate {
        is_private: b.is_private,
        is_food: b.is_food,
        back_url: base_list_url.into(),
        back_label: if b.is_private {
            "返回隐私账单".into()
        } else {
            "返回账单".into()
        },
        record_type,
        happened_at: b.happened_at.format(TIME_FMT).to_string(),
        account_id,
        account_name,
        category: crypto::decrypt_string(&dek, &b.category),
        note: crypto::decrypt_string(&dek, &b.note),
        amount: format!(
            "{}{}",
            if incoming { "+" } else { "-" },
            currency::format(amount_cents, &bill_currency)
        ),
        aa_net_amount,
        aa_net_class,
        aa_net_label,
        refund_summary,
        money_class: if incoming {
            "text-green-600"
        } else {
            "text-red-600"
        }
        .into(),
        edit_url,
        refund_url,
        share_url,
        aa_new_url,
        delete_action,
        delete_confirm,
        installment_url: plan
            .map(|p| format!("/installments/{}", p.id))
            .unwrap_or_default(),
        aa_group_url,
        aa_splits,
        aa_parent: aa_parent_model.as_ref().map(to_related),
        aa_children: aa_children_models.iter().map(to_related).collect(),
        refund_parent: refund_parent_model.as_ref().map(to_related),
        refund_children: refund_children_models.iter().map(to_related).collect(),
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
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
    let partially_refunded = if plan.is_none() {
        super::refunds::is_partially_refunded(&state, &dek, &b).await?
    } else {
        false
    };
    let metadata_only = plan.is_some() || partially_refunded;
    if !metadata_only || b.refund_of_bill_id.is_some() {
        super::refunds::ensure_editable(&state, &b).await?;
    }
    let current_account = account::Entity::find_by_id(b.account_id)
        .one(&state.db)
        .await
        .map_err(err500)?;
    let account_is_transit = current_account
        .as_ref()
        .is_some_and(|a| a.kind == "stored_value" && a.is_transit_card);
    let accounts = if metadata_only {
        Vec::new()
    } else {
        account_options(&state, &dek).await?
    };
    let mut categories = category_options(&state, &dek).await?;
    if metadata_only {
        categories.retain(|category| category.kind == "expense");
    }
    let metadata_hint = if plan.is_some() {
        "分期账单仅可修改分类与备注（可同时标注抵扣关联）；金额、账户、时间、隐私状态及分期计划保持不变。"
            .to_string()
    } else if partially_refunded {
        "部分退款账单仅可修改分类、备注与抵扣关联；金额、账户、时间与隐私状态保持不变。".to_string()
    } else {
        String::new()
    };
    let heading = if plan.is_some() {
        "编辑分期账单分类与备注"
    } else if partially_refunded {
        "编辑部分退款账单"
    } else {
        "编辑账单"
    }
    .to_string();
    let cancel_url = plan
        .map(|plan| format!("/installments/{}", plan.id))
        .unwrap_or_else(|| {
            if b.is_private {
                "/privacy/bills".into()
            } else {
                "/bills".into()
            }
        });
    let fully_refunded = super::refunds::is_fully_refunded_on(&state.db, &dek, &b).await?;
    let (aa_income_options, aa_expense_options) = if fully_refunded {
        (Vec::new(), Vec::new())
    } else {
        load_aa_options(
            &state,
            &dek,
            b.is_private,
            Some(b.id),
            b.aa_of_bill_id,
            Some(b.id),
        )
        .await?
    };
    let html = BillFormTemplate {
        heading,
        action: format!("/bills/{id}/edit"),
        accounts,
        categories,
        account_id: b.account_id,
        account_is_transit,
        kind: b.kind,
        amount: super::fmt_cents(crypto::decrypt_cents(&dek, &b.amount)),
        category: crypto::decrypt_string(&dek, &b.category),
        note: crypto::decrypt_string(&dek, &b.note),
        happened_at: b.happened_at.format(TIME_FMT).to_string(),
        is_private: b.is_private,
        is_aa: b.is_aa,
        aa_of_bill_id: b.aa_of_bill_id.unwrap_or(0),
        allow_offset: !fully_refunded,
        aa_income_options,
        aa_expense_options,
        metadata_only,
        metadata_hint,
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
    Form(fields): Form<Vec<(String, String)>>,
) -> HandlerResult<Redirect> {
    let _balance_guard = state.balance_writes.lock().await;
    let form = BillUpdateFormData::from_fields(fields)?;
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
    let partially_refunded = if plan.is_none() {
        super::refunds::is_partially_refunded(&state, &dek, &b).await?
    } else {
        false
    };
    if plan.is_some() || partially_refunded {
        if b.refund_of_bill_id.is_some() {
            super::refunds::ensure_editable(&state, &b).await?;
        }
        if form.account_id.is_some()
            || form.kind.is_some()
            || form.amount.is_some()
            || form.happened_at.is_some()
            || form.is_private.is_some()
        {
            return Err(bad_request(if plan.is_some() {
                "分期账单仅允许修改分类、备注与抵扣关联"
            } else {
                "部分退款账单仅允许修改分类、备注与抵扣关联"
            }));
        }
        let category_name = form.category.trim();
        let category = selected_category(&state, &dek, "expense", category_name).await?;
        if let Some(orig_account) = account::Entity::find_by_id(b.account_id)
            .one(&state.db)
            .await
            .map_err(err500)?
        {
            ensure_transit_card_category(&orig_account, "expense", category_name)?;
        }
        let is_private = b.is_private;
        let fully_refunded = super::refunds::is_fully_refunded_on(&state.db, &dek, &b).await?;
        let update_aa = form.aa_form_present
            || form.is_aa.is_some()
            || !form.aa_income_ids.is_empty()
            || form.aa_of_bill_id.is_some();
        let aa_child_ids = if update_aa {
            parse_id_list(&form.aa_income_ids)?
        } else {
            Vec::new()
        };
        let next_is_aa = if update_aa {
            form.is_aa.unwrap_or(false) || !aa_child_ids.is_empty()
        } else {
            b.is_aa
        };
        let next_aa_of_bill_id = if update_aa {
            parse_optional_aa_expense_id(form.aa_of_bill_id.as_deref().unwrap_or(""))?
        } else {
            b.aa_of_bill_id
        };
        if next_is_aa && next_aa_of_bill_id.is_some() {
            return Err(bad_request(
                "一笔账单不能同时作为抵扣母账单并挂钩到其他母账单",
            ));
        }
        if fully_refunded && update_aa && (next_is_aa || next_aa_of_bill_id.is_some()) {
            return Err(bad_request("全额退款的支出账单不允许设置抵扣"));
        }
        let transaction = state.db.begin().await.map_err(err500)?;
        if let Some(target_id) = next_aa_of_bill_id {
            if target_id == id {
                return Err(bad_request("账单不能关联到自身"));
            }
            validate_offset_parent_on(&transaction, &dek, target_id, "expense", is_private).await?;
        }
        let mut active = b.into_active_model();
        active.category = Set(crypto::encrypt(&dek, category_name.as_bytes()));
        active.category_id = Set(Some(category.id));
        active.is_food = Set(category.is_food);
        active.is_aa = Set(next_is_aa);
        active.aa_of_bill_id = Set(next_aa_of_bill_id);
        active.note = Set(crypto::encrypt(&dek, form.note.trim().as_bytes()));
        active.update(&transaction).await.map_err(err500)?;
        if update_aa {
            if next_is_aa {
                sync_offset_children_on(
                    &transaction,
                    &dek,
                    id,
                    "expense",
                    is_private,
                    &aa_child_ids,
                )
                .await?;
            } else {
                unlink_aa_incomes_on(&transaction, id).await?;
            }
        }
        transaction.commit().await.map_err(err500)?;
        return Ok(Redirect::to(&if is_private {
            "/privacy/bills".into()
        } else if let Some(plan) = plan {
            format!("/installments/{}", plan.id)
        } else {
            "/bills".into()
        }));
    }
    super::refunds::ensure_editable(&state, &b).await?;
    let aa_form_present = form.aa_form_present;
    let is_aa_explicit = form.is_aa.is_some();
    let aa_of_bill_id_explicit = form.aa_of_bill_id.is_some();
    let aa_income_ids_explicit = !form.aa_income_ids.is_empty();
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
        is_aa: form.is_aa.unwrap_or(false),
        aa_income_ids: form.aa_income_ids,
        aa_of_bill_id: form.aa_of_bill_id.unwrap_or_default(),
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
    let target_account = account::Entity::find_by_id(parsed.account_id)
        .one(&state.db)
        .await
        .map_err(err500)?
        .ok_or_else(|| bad_request("账户不存在"))?;
    ensure_transit_card_category(&target_account, &parsed.kind, &parsed.category)?;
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
    let old_kind = b.kind.clone();
    let old_is_private = b.is_private;
    let old_is_aa = b.is_aa;
    let old_aa_of_bill_id = b.aa_of_bill_id;
    let update_offset =
        aa_form_present || is_aa_explicit || aa_income_ids_explicit || aa_of_bill_id_explicit;
    let next_is_aa = if update_offset {
        parsed.is_aa
    } else if old_kind == parsed.kind {
        old_is_aa
    } else {
        false
    };
    let next_aa_of_bill_id = if update_offset {
        parsed.aa_of_bill_id
    } else if old_kind == parsed.kind {
        old_aa_of_bill_id
    } else {
        None
    };
    if next_is_aa && next_aa_of_bill_id.is_some() {
        return Err(bad_request(
            "一笔账单不能同时作为抵扣母账单并挂钩到其他母账单",
        ));
    }
    let transaction = state.db.begin().await.map_err(err500)?;
    if let Some(target_id) = next_aa_of_bill_id {
        if target_id == id {
            return Err(bad_request("账单不能关联到自身"));
        }
        validate_offset_parent_on(
            &transaction,
            &dek,
            target_id,
            &parsed.kind,
            parsed.is_private,
        )
        .await?;
    }
    if old_is_private != parsed.is_private && !update_offset {
        if bill::Entity::find()
            .filter(bill::Column::AaOfBillId.eq(id))
            .one(&transaction)
            .await
            .map_err(err500)?
            .is_some()
        {
            return Err(bad_request("更改隐私状态前请先解除已关联的抵扣子账单"));
        }
    }
    if old_kind != parsed.kind && !update_offset {
        unlink_aa_incomes_on(&transaction, id).await?;
    }
    let mut active = b.into_active_model();
    active.account_id = Set(parsed.account_id);
    active.kind = Set(parsed.kind.clone());
    active.amount = Set(crypto::encrypt_cents(&dek, parsed.amount));
    active.category = Set(crypto::encrypt(&dek, parsed.category.as_bytes()));
    active.category_id = Set(Some(category.id));
    active.is_food = Set(category.is_food);
    active.is_private = Set(parsed.is_private);
    active.is_aa = Set(next_is_aa);
    active.aa_of_bill_id = Set(next_aa_of_bill_id);
    active.note = Set(crypto::encrypt(&dek, parsed.note.as_bytes()));
    active.happened_at = Set(parsed.happened_at);
    active.update(&transaction).await.map_err(err500)?;
    if update_offset {
        if next_is_aa {
            sync_offset_children_on(
                &transaction,
                &dek,
                id,
                &parsed.kind,
                parsed.is_private,
                &parsed.aa_income_ids,
            )
            .await?;
        } else {
            unlink_aa_incomes_on(&transaction, id).await?;
        }
    }
    if parsed.is_private {
        let bundle_needle = format!(",{id},");
        bill_share::Entity::delete_many()
            .filter(
                Condition::any()
                    .add(bill_share::Column::SourceBillId.eq(id))
                    .add(bill_share::Column::SourceBillIds.contains(&bundle_needle)),
            )
            .exec(&transaction)
            .await
            .map_err(err500)?;
        super::aa::revoke_public_shares_for_bill_on(&transaction, id).await?;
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
    unlink_aa_incomes_on(&transaction, id).await?;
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
