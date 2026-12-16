use askama::Template;
use axum::{
    extract::{Extension, State},
    http::StatusCode,
    response::{Html, Redirect},
};
use chrono::{Datelike, Duration, NaiveDate};
use sea_orm::{EntityTrait, QueryOrder};
use std::collections::{HashMap, HashSet};

use crate::{
    credit_dates::BillingCutoff,
    credit_statements::{self, Ledger},
    crypto, currency,
    entity::{
        account, account_detail, balance_adjustment, bill, debt_record, installment_item,
        installment_plan, meta, savings_project, subscription, transfer,
    },
    AppState, SessionDek,
};

type HandlerResult<T> = Result<T, (StatusCode, String)>;
const TIME_FMT: &str = "%Y-%m-%dT%H:%M";

fn err500(e: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

struct FundPreview {
    name: String,
    value: String,
    profit: String,
    profit_percent: String,
    has_profit: bool,
    positive: bool,
    negative: bool,
}

struct AccountSummary {
    id: i64,
    name: String,
    balance: String,
    funds: Vec<FundPreview>,
    fund_count: usize,
    profit: String,
    profit_percent: String,
    has_profit: bool,
    positive: bool,
    negative: bool,
    excluded_fund_count: usize,
}

struct AccountGroup {
    label: String,
    count: usize,
    subtotal: String,
    is_investment: bool,
    accounts: Vec<AccountSummary>,
}

struct InvestmentSummary {
    funds: Vec<FundPreview>,
    profit: String,
    profit_percent: String,
    has_profit: bool,
    positive: bool,
    negative: bool,
    excluded_fund_count: usize,
}

const ACCOUNT_GROUP_ORDER: &[&str] = &["payment", "bank", "stored_value", "investment", "other"];

fn account_group_key(kind: &str) -> &'static str {
    match kind {
        "payment" => "payment",
        "bank" => "bank",
        "stored_value" => "stored_value",
        "investment" => "investment",
        "credit_card" => "credit_card",
        "credit_service" => "credit_service",
        _ => "other",
    }
}

fn account_group_label(kind: &str) -> &'static str {
    match kind {
        "payment" => "支付账户",
        "bank" => "银行账户",
        "stored_value" => "储值卡账户",
        "investment" => "投资分类",
        "credit_card" => "信用卡",
        "credit_service" => "信贷服务",
        _ => "其他账户",
    }
}

fn add_net_invested(
    net_invested: &mut HashMap<i64, i64>,
    account_id: i64,
    delta: i64,
) -> HandlerResult<()> {
    let current = net_invested.get(&account_id).copied().unwrap_or_default();
    net_invested.insert(
        account_id,
        current
            .checked_add(delta)
            .ok_or_else(|| err500("投入本金超出范围"))?,
    );
    Ok(())
}

fn push_account_summary(
    grouped: &mut HashMap<&'static str, Vec<AccountSummary>>,
    subtotals: &mut HashMap<&'static str, i64>,
    kind: &str,
    summary: AccountSummary,
    converted_balance: i64,
) -> HandlerResult<()> {
    let key = account_group_key(kind);
    grouped.entry(key).or_default().push(summary);
    let subtotal = subtotals.entry(key).or_insert(0);
    *subtotal = subtotal
        .checked_add(converted_balance)
        .ok_or_else(|| err500("账户小计超出范围"))?;
    Ok(())
}

fn signed_money(cents: i64, currency: &str) -> HandlerResult<String> {
    if cents > 0 {
        Ok(format!("+{}", currency::format(cents, currency)))
    } else if cents < 0 {
        let absolute = cents.checked_neg().ok_or_else(|| err500("金额超出范围"))?;
        Ok(format!("-{}", currency::format(absolute, currency)))
    } else {
        Ok(currency::format(0, currency))
    }
}

fn profit_percent(profit: i64, invested: i64) -> String {
    if invested <= 0 {
        return String::new();
    }
    let percent = (rust_decimal::Decimal::from(profit) * rust_decimal::Decimal::from(100)
        / rust_decimal::Decimal::from(invested))
    .round_dp(1);
    let text = percent.normalize().to_string();
    if percent > rust_decimal::Decimal::ZERO {
        format!("+{text}%")
    } else {
        format!("{text}%")
    }
}

fn profit_texts(
    has_profit: bool,
    profit: i64,
    invested: i64,
    currency: &str,
) -> HandlerResult<(String, String, bool, bool)> {
    if !has_profit {
        return Ok(("—".into(), String::new(), false, false));
    }
    Ok((
        signed_money(profit, currency)?,
        profit_percent(profit, invested),
        profit > 0,
        profit < 0,
    ))
}

/// P/L preview: current fund value minus cumulative net transfer principal.
/// Funds without net principal keep "—" instead of inventing a cost basis.
fn investment_summary(
    dek: &crypto::Dek,
    root: &account::Model,
    funds: &[&account::Model],
    details: &HashMap<i64, account_detail::Model>,
    balances: &HashMap<i64, i64>,
    net_invested: &HashMap<i64, i64>,
) -> HandlerResult<InvestmentSummary> {
    let mut rows = Vec::with_capacity(funds.len());
    let mut basis_total = 0i64;
    let mut value_with_basis = 0i64;
    let mut excluded_fund_count = 0usize;
    for fund in funds {
        let value = *balances
            .get(&fund.id)
            .ok_or_else(|| err500("基金余额缺失"))?;
        let invested = net_invested.get(&fund.id).copied().unwrap_or_default();
        let has_profit = invested > 0;
        let profit = if has_profit {
            basis_total = basis_total
                .checked_add(invested)
                .ok_or_else(|| err500("投入本金超出范围"))?;
            value_with_basis = value_with_basis
                .checked_add(value)
                .ok_or_else(|| err500("持仓价值超出范围"))?;
            value
                .checked_sub(invested)
                .ok_or_else(|| err500("盈亏超出范围"))?
        } else {
            if value != 0 {
                excluded_fund_count += 1;
            }
            0
        };
        let (text, percent, positive, negative) =
            profit_texts(has_profit, profit, invested, &root.currency)?;
        rows.push(FundPreview {
            name: super::bills::account_display_name(dek, fund, details.get(&fund.id)),
            value: currency::format(value, &root.currency),
            profit: text,
            profit_percent: percent,
            has_profit,
            positive,
            negative,
        });
    }
    let has_profit = basis_total > 0;
    let profit = if has_profit {
        value_with_basis
            .checked_sub(basis_total)
            .ok_or_else(|| err500("盈亏超出范围"))?
    } else {
        0
    };
    let (text, percent, positive, negative) =
        profit_texts(has_profit, profit, basis_total, &root.currency)?;
    Ok(InvestmentSummary {
        funds: rows,
        profit: text,
        profit_percent: percent,
        has_profit,
        positive,
        negative,
        excluded_fund_count,
    })
}

pub(crate) struct CreditDueSummary {
    pub due_date: String,
    pub billed_total: String,
    pub paid_total: String,
    pub has_paid: bool,
    pub ordinary: String,
    pub installment: String,
    pub total: String,
    pub overdue: bool,
}

pub(crate) struct CreditAccountSummary {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub billing_cutoff_label: String,
    pub used: String,
    pub available: String,
    pub limit: String,
    pub overpayment: String,
    pub has_overpayment: bool,
    pub prepayment: String,
    pub has_prepayment: bool,
    pub unbilled: String,
    pub unbilled_installment: String,
    pub unbilled_total: String,
    pub unbilled_paid: String,
    pub has_unbilled_paid: bool,
    pub due: Vec<CreditDueSummary>,
    pub due_ordinary_total: String,
    pub due_installment_total: String,
    pub due_total: String,
    pub due_billed_total: String,
    pub due_paid_total: String,
    pub has_due_paid: bool,
    pub latest_settled: Option<CreditDueSummary>,
    pub installment_principal: String,
    pub next_installment: Option<CreditDueSummary>,
    pub has_adjustments: bool,
    pub has_future_entries: bool,
    pub usage_percent: i64,
    pub danger: bool,
}

struct InstallmentOverviewRow {
    title: String,
    account_name: String,
    period_progress: String,
    remaining_principal: String,
    due_at: String,
    amount: String,
    url: String,
    overdue: bool,
    due_soon: bool,
    needs_review: bool,
}

struct SubscriptionOverviewRow {
    title: String,
    detail: String,
    due_at: String,
    amount: String,
    url: String,
    overdue: bool,
    due_soon: bool,
    auto_debit: bool,
}

struct AutoDebitWarning {
    title: String,
    detail: String,
    amount: String,
    due_at: String,
    overdue: bool,
}

struct FundValuationReminder {
    parent_id: i64,
    name: String,
    parent_name: String,
    amount: String,
    days_since: i64,
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct DashboardTemplate {
    account_groups: Vec<AccountGroup>,
    credit_accounts: Vec<CreditAccountSummary>,
    auto_debit_warnings: Vec<AutoDebitWarning>,
    net_assets: String,
    liquid_assets: String,
    assets_without_installments: String,
    installment_principal_total: String,
    has_installment_principal: bool,
    total_income: String,
    year_income: String,
    month_income: String,
    total_expense: String,
    year_expense: String,
    month_expense: String,
    receivable: String,
    payable: String,
    subscription_items: Vec<SubscriptionOverviewRow>,
    subscription_active_count: usize,
    subscription_renew_count: usize,
    subscription_annual_total: String,
    installment_reminders: Vec<InstallmentOverviewRow>,
    installment_reminder_count: usize,
    budget_statuses: Vec<super::budgets::BudgetStatus>,
    valuation_reminders: Vec<FundValuationReminder>,
    valuation_reminder_count: usize,
    installment_reconcile_needed: bool,
    savings_projects: Vec<DashboardSavings>,
}

struct DashboardSavings {
    name: String,
    account_name: String,
    saved: String,
    target: String,
    progress: String,
    end_at: String,
}

fn liquid_balance(kind: &str, balance: i64, reserved: i64) -> i64 {
    match kind {
        "investment" => 0,
        "credit_card" | "credit_service" => balance.max(0),
        _ => balance.saturating_sub(reserved.max(0)).max(0),
    }
}

fn account_kind_label(kind: &str) -> &'static str {
    match kind {
        "payment" => "支付",
        "bank" => "银行",
        "stored_value" => "储值卡",
        "credit_card" => "信用卡",
        "credit_service" => "信贷服务",
        "investment" => "投资分类",
        "investment_fund" => "基金",
        _ => "其他",
    }
}

struct CreditAmounts {
    used: i64,
    available: i64,
    usage_percent: i64,
    danger: bool,
}

fn credit_amounts(balance: i64, limit: i64) -> CreditAmounts {
    let used = balance.checked_neg().unwrap_or(i64::MAX).max(0);
    let available = limit.saturating_sub(used).max(0);
    let usage_percent = if limit > 0 {
        (i128::from(used) * 100 / i128::from(limit)).min(100) as i64
    } else if used > 0 {
        100
    } else {
        0
    };
    CreditAmounts {
        used,
        available,
        usage_percent,
        danger: used > 0 && (available == 0 || (limit > 0 && available <= limit / 5)),
    }
}

fn credit_due_summary(
    amount: credit_statements::DueAmount,
    account_currency: &str,
    today: NaiveDate,
) -> CreditDueSummary {
    CreditDueSummary {
        due_date: amount.due_date.format("%Y年%m月%d日").to_string(),
        billed_total: currency::format(amount.billed_total, account_currency),
        paid_total: currency::format(amount.paid_total, account_currency),
        has_paid: amount.paid_total > 0,
        ordinary: currency::format(amount.ordinary, account_currency),
        installment: currency::format(amount.installment, account_currency),
        total: currency::format(amount.total, account_currency),
        overdue: amount.total > 0 && amount.due_date < today,
    }
}

pub(crate) fn build_credit_account_summary(
    name: String,
    account: &account::Model,
    detail: Option<&account_detail::Model>,
    balance: i64,
    limit: i64,
    statement: credit_statements::Statement,
    today: NaiveDate,
) -> HandlerResult<CreditAccountSummary> {
    let amounts = credit_amounts(balance, limit);
    let due_ordinary_total = statement.due_ordinary_total().map_err(err500)?;
    let due_installment_total = statement.due_installment_total().map_err(err500)?;
    let due_total = statement.due_total().map_err(err500)?;
    let due_billed_total = statement.due_billed_total().map_err(err500)?;
    let due_paid_total = statement.due_paid_total().map_err(err500)?;
    let unbilled_total = statement.unbilled_total().map_err(err500)?;
    let unbilled_paid = statement.unbilled_paid_total().map_err(err500)?;
    let overpayment = balance.max(0);
    let show_prepayment = balance <= 0 && statement.prepayment > 0;
    let billing_cutoff_label = BillingCutoff::resolve(&account.kind, detail)
        .map(BillingCutoff::summary_label)
        .unwrap_or_default();
    Ok(CreditAccountSummary {
        id: account.id,
        name,
        kind: account_kind_label(&account.kind).into(),
        billing_cutoff_label,
        used: currency::format(amounts.used, &account.currency),
        available: currency::format(amounts.available, &account.currency),
        limit: currency::format(limit, &account.currency),
        overpayment: currency::format(overpayment, &account.currency),
        has_overpayment: overpayment > 0,
        prepayment: currency::format(statement.prepayment, &account.currency),
        has_prepayment: show_prepayment,
        unbilled: currency::format(statement.unbilled, &account.currency),
        unbilled_installment: currency::format(statement.unbilled_installment, &account.currency),
        unbilled_total: currency::format(unbilled_total, &account.currency),
        unbilled_paid: currency::format(unbilled_paid, &account.currency),
        has_unbilled_paid: unbilled_paid > 0,
        due_ordinary_total: currency::format(due_ordinary_total, &account.currency),
        due_installment_total: currency::format(due_installment_total, &account.currency),
        due_total: currency::format(due_total, &account.currency),
        due_billed_total: currency::format(due_billed_total, &account.currency),
        due_paid_total: currency::format(due_paid_total, &account.currency),
        has_due_paid: due_paid_total > 0,
        due: statement
            .due
            .into_iter()
            .map(|due| credit_due_summary(due, &account.currency, today))
            .collect(),
        latest_settled: statement
            .latest_settled_due
            .map(|due| credit_due_summary(due, &account.currency, today)),
        installment_principal: currency::format(statement.installment_principal, &account.currency),
        next_installment: statement
            .next_installment
            .map(|due| credit_due_summary(due, &account.currency, today)),
        has_adjustments: statement.has_adjustments,
        has_future_entries: statement.has_future_entries,
        usage_percent: amounts.usage_percent,
        danger: amounts.danger,
    })
}

// Reuse the account balance rules against the same snapshot as the estimates.
fn snapshot_balances(
    accounts: &[account::Model],
    ledger: &Ledger<'_>,
    dek: &crypto::Dek,
) -> HandlerResult<HashMap<i64, i64>> {
    let mut balances = HashMap::with_capacity(accounts.len());
    for account in accounts
        .iter()
        .filter(|account| crate::investment_funds::is_money_account(account))
    {
        let balance = super::accounts::transaction_balance_from_records(
            dek,
            account.id,
            ledger.bills,
            ledger.transfers,
            ledger.debts,
        )?
        .checked_add(crypto::decrypt_cents(dek, &account.balance_offset))
        .ok_or_else(|| err500("余额超出范围"))?;
        balances.insert(account.id, balance);
    }
    crate::investment_funds::roll_up_balances(accounts, &mut balances)?;
    Ok(balances)
}

pub async fn show(
    State(state): State<AppState>,
    Extension(SessionDek(dek)): Extension<SessionDek>,
    Extension(time_zone): Extension<super::ClientTimeZone>,
) -> HandlerResult<Html<String>> {
    let today = time_zone.today();
    let balance_guard = state.balance_writes.lock().await;
    let accounts = account::Entity::find()
        .order_by_asc(account::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let account_currencies: HashMap<i64, String> = accounts
        .iter()
        .map(|account| (account.id, account.currency.clone()))
        .collect();
    let details: HashMap<i64, account_detail::Model> = account_detail::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .map(|detail| (detail.account_id, detail))
        .collect();
    let bills = bill::Entity::find().all(&state.db).await.map_err(err500)?;
    let refunds = super::refunds::RefundTotals::new(&dek, &bills);
    let transfers = transfer::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?;
    let debt_records = debt_record::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?;
    let adjustments = balance_adjustment::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?;
    let reminder_plans: HashMap<i64, installment_plan::Model> = installment_plan::Entity::find()
        .all(&state.db)
        .await
        .map_err(err500)?
        .into_iter()
        .filter(|plan| plan.deleted_at.is_none())
        .map(|plan| (plan.id, plan))
        .collect();
    let installment_items = installment_item::Entity::find()
        .order_by_asc(installment_item::Column::DueDate)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let installment_reconcile_state = meta::Entity::find_by_id(1)
        .one(&state.db)
        .await
        .map_err(err500)?
        .map(|meta| meta.installment_reconcile_state)
        .unwrap_or_default();
    let installment_reconcile_needed = installment_reconcile_state.is_empty()
        && installment_items.iter().any(|item| item.paid_at.is_none());
    let ledger = Ledger {
        bills: &bills,
        transfers: &transfers,
        debts: &debt_records,
        adjustments: &adjustments,
        plans: &reminder_plans,
        items: &installment_items,
    };
    let account_balances = snapshot_balances(&accounts, &ledger, &dek)?;
    let mut statements = HashMap::new();
    let mut installment_principals: HashMap<i64, i64> = HashMap::new();
    let mut settled_installment_items = HashSet::new();
    let mut remaining_installment_items: HashMap<i64, i64> = HashMap::new();
    for account in accounts.iter().filter(|account| {
        account.parent_id.is_none()
            && matches!(account.kind.as_str(), "credit_card" | "credit_service")
    }) {
        let detail = details.get(&account.id);
        let balance = account_balances.get(&account.id).copied().unwrap_or(0);
        let limit = detail
            .map(|detail| crypto::decrypt_cents(&dek, &detail.credit_limit))
            .unwrap_or_default();
        let has_unpaid_plan = reminder_plans
            .values()
            .any(|plan| plan.account_id == account.id);
        let need_card = balance != 0 && !(account.kind == "credit_card" && limit == 0);
        if !need_card && !has_unpaid_plan {
            if balance != 0 {
                statements.insert(account.id, (limit, None));
            }
            continue;
        }
        let statement =
            credit_statements::calculate(account, detail, &ledger, &dek, time_zone, today)
                .map_err(err500)?;
        if statement.installment_principal > 0 {
            installment_principals.insert(account.id, statement.installment_principal);
        }
        settled_installment_items
            .extend(statement.ordinary_settled_installment_items.iter().copied());
        remaining_installment_items.extend(
            statement
                .ordinary_installment_remaining
                .iter()
                .map(|(&id, &rem)| (id, rem)),
        );
        if balance != 0 {
            let stored = if account.kind == "credit_card" && limit == 0 {
                None
            } else {
                Some(statement)
            };
            statements.insert(account.id, (limit, stored));
        }
    }
    drop(balance_guard);
    let default_currency = currency::default_currency(&state).await.map_err(err500)?;
    let subscriptions = subscription::Entity::find()
        .order_by_asc(subscription::Column::ExpiresAt)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let mut currencies = accounts
        .iter()
        .map(|account| account.currency.clone())
        .collect::<Vec<_>>();
    for item in subscriptions.iter().filter(|item| !item.paused) {
        currencies.push(item.currency.clone());
    }
    let rates = currency::RateTable::load(&state, currencies, &default_currency, today)
        .await
        .map_err(err500)?;
    let reminder_bills: HashMap<i64, &bill::Model> =
        bills.iter().map(|bill| (bill.id, bill)).collect();
    let account_names = super::bills::account_display_names(&dek, &accounts, &details);
    let mut funds_by_parent: HashMap<i64, Vec<&account::Model>> = HashMap::new();
    for fund in accounts
        .iter()
        .filter(|account| account.kind == "investment_fund")
    {
        let parent = fund.parent_id.ok_or_else(|| err500("基金缺少投资分组"))?;
        funds_by_parent.entry(parent).or_default().push(fund);
    }
    let mut net_invested: HashMap<i64, i64> = HashMap::new();
    for transfer in &transfers {
        let outgoing = crypto::decrypt_cents(&dek, &transfer.amount);
        let incoming = super::transfer_to_cents(&dek, transfer);
        add_net_invested(
            &mut net_invested,
            transfer.from_account_id,
            outgoing
                .checked_neg()
                .ok_or_else(|| err500("投入本金超出范围"))?,
        )?;
        add_net_invested(&mut net_invested, transfer.to_account_id, incoming)?;
    }
    let due_valuations = crate::investment_funds::valuation_reminders(
        &dek,
        &accounts,
        &account_balances,
        chrono::Utc::now(),
    )?;
    let valuation_reminder_count = due_valuations.len();
    let valuation_reminders = due_valuations
        .into_iter()
        .map(|fund| FundValuationReminder {
            parent_id: fund.parent_id,
            name: fund.name,
            parent_name: fund.parent_name,
            amount: currency::format(fund.amount, &fund.currency),
            days_since: fund.days_since,
        })
        .collect();
    let savings = savings_project::Entity::find()
        .order_by_asc(savings_project::Column::Id)
        .all(&state.db)
        .await
        .map_err(err500)?;
    let mut reserved_by_account: HashMap<i64, i64> = HashMap::new();
    for project in &savings {
        let reserved = super::savings::saved_amount(project, &dek);
        if reserved > 0 {
            let entry = reserved_by_account.entry(project.account_id).or_default();
            *entry = entry.saturating_add(reserved);
        }
    }
    let mut net_assets = 0i64;
    let mut liquid_assets = 0i64;
    let mut total_installment_principal = 0i64;
    let mut grouped_accounts: HashMap<&'static str, Vec<AccountSummary>> = HashMap::new();
    let mut group_subtotals: HashMap<&'static str, i64> = HashMap::new();
    let mut credit_accounts = Vec::new();
    for account in accounts
        .iter()
        .filter(|account| account.parent_id.is_none())
    {
        let balance = *account_balances
            .get(&account.id)
            .ok_or_else(|| err500("账户余额缺失"))?;
        let converted = rates.convert(balance, &account.currency).map_err(err500)?;
        net_assets = net_assets
            .checked_add(converted)
            .ok_or_else(|| err500("资产金额超出范围"))?;
        let reserved = reserved_by_account.get(&account.id).copied().unwrap_or(0);
        let liquid_native = liquid_balance(&account.kind, balance, reserved);
        if liquid_native > 0 {
            let converted_liquid = rates
                .convert(liquid_native, &account.currency)
                .map_err(err500)?;
            liquid_assets = liquid_assets
                .checked_add(converted_liquid)
                .ok_or_else(|| err500("资产金额超出范围"))?;
        }
        let installment_principal = installment_principals
            .get(&account.id)
            .copied()
            .unwrap_or(0)
            .max(0);
        if installment_principal > 0 {
            let converted_principal = rates
                .convert(installment_principal, &account.currency)
                .map_err(err500)?;
            total_installment_principal = total_installment_principal
                .checked_add(converted_principal)
                .ok_or_else(|| err500("资产金额超出范围"))?;
        }
        let name = account_names.get(&account.id).cloned().unwrap_or_default();
        if matches!(account.kind.as_str(), "credit_card" | "credit_service") {
            if balance == 0 {
                continue;
            }
            let (limit, statement) = statements
                .remove(&account.id)
                .ok_or_else(|| err500("信用账户账单估算缺失"))?;
            if account.kind == "credit_card" && limit == 0 {
                push_account_summary(
                    &mut grouped_accounts,
                    &mut group_subtotals,
                    "bank",
                    AccountSummary {
                        id: account.id,
                        name: format!("{name}（信用卡）"),
                        balance: currency::format(balance, &account.currency),
                        funds: Vec::new(),
                        fund_count: 0,
                        profit: String::new(),
                        profit_percent: String::new(),
                        has_profit: false,
                        positive: false,
                        negative: false,
                        excluded_fund_count: 0,
                    },
                    converted,
                )?;
                continue;
            }
            let statement = statement.ok_or_else(|| err500("信用账户账单估算缺失"))?;
            credit_accounts.push(build_credit_account_summary(
                name,
                account,
                details.get(&account.id),
                balance,
                limit,
                statement,
                today,
            )?);
        } else if account.kind == "investment" {
            let summary = investment_summary(
                &dek,
                account,
                funds_by_parent
                    .get(&account.id)
                    .map(Vec::as_slice)
                    .unwrap_or_default(),
                &details,
                &account_balances,
                &net_invested,
            )?;
            let fund_count = summary.funds.len();
            push_account_summary(
                &mut grouped_accounts,
                &mut group_subtotals,
                &account.kind,
                AccountSummary {
                    id: account.id,
                    name,
                    balance: currency::format(balance, &account.currency),
                    funds: summary.funds,
                    fund_count,
                    profit: summary.profit,
                    profit_percent: summary.profit_percent,
                    has_profit: summary.has_profit,
                    positive: summary.positive,
                    negative: summary.negative,
                    excluded_fund_count: summary.excluded_fund_count,
                },
                converted,
            )?;
        } else {
            push_account_summary(
                &mut grouped_accounts,
                &mut group_subtotals,
                &account.kind,
                AccountSummary {
                    id: account.id,
                    name,
                    balance: currency::format(balance, &account.currency),
                    funds: Vec::new(),
                    fund_count: 0,
                    profit: String::new(),
                    profit_percent: String::new(),
                    has_profit: false,
                    positive: false,
                    negative: false,
                    excluded_fund_count: 0,
                },
                converted,
            )?;
        }
    }
    let account_groups = ACCOUNT_GROUP_ORDER
        .iter()
        .filter_map(|key| {
            let accounts = grouped_accounts.remove(key)?;
            Some(AccountGroup {
                label: account_group_label(key).into(),
                count: accounts.len(),
                subtotal: currency::format(
                    group_subtotals.get(key).copied().unwrap_or_default(),
                    &default_currency,
                ),
                is_investment: *key == "investment",
                accounts,
            })
        })
        .collect::<Vec<_>>();
    let now = chrono::Utc::now().naive_utc();
    let reminder_deadline = now + Duration::days(7);
    let mut all_subscriptions = Vec::new();
    let mut subscription_active_count = 0usize;
    let mut subscription_renew_count = 0usize;
    let mut subscription_annual_total_cents = 0i64;
    let mut auto_debit_warnings = Vec::new();
    for item in &subscriptions {
        if item.paused {
            continue;
        }
        subscription_active_count += 1;
        let name = crypto::decrypt_string(&dek, &item.name);
        let amount = crypto::decrypt_cents(&dek, &item.amount);
        if let Ok(annual_native) = super::subscriptions::annual_estimate_cents(amount, &item.period)
        {
            if let Ok(annual_default) = rates.convert(annual_native, &item.currency) {
                subscription_annual_total_cents =
                    subscription_annual_total_cents.saturating_add(annual_default);
            }
        }
        let overdue = item.expires_at < now;
        let due_soon = !overdue && item.expires_at <= reminder_deadline;
        if overdue || due_soon {
            subscription_renew_count += 1;
        }
        let auto_debit = item.auto_debit_account_id.is_some();
        let auto_detail = item
            .auto_debit_account_id
            .and_then(|id| account_names.get(&id))
            .map(|name| format!(" · 自动扣款（{name}）"))
            .unwrap_or_default();
        all_subscriptions.push(SubscriptionOverviewRow {
            title: name.clone(),
            detail: format!(
                "{} · {}{auto_detail}",
                crypto::decrypt_string(&dek, &item.category),
                super::subscriptions::period_label(&item.period),
            ),
            due_at: item.expires_at.format(TIME_FMT).to_string(),
            amount: currency::format(amount, &item.currency),
            url: format!("/subscriptions/{}/edit", item.id),
            overdue,
            due_soon,
            auto_debit,
        });
        let Some(account_id) = item.auto_debit_account_id else {
            continue;
        };
        let check_days = item.balance_check_days.clamp(0, 30);
        if now < item.expires_at - Duration::days(i64::from(check_days)) {
            continue;
        }
        let warning = match accounts.iter().find(|account| account.id == account_id) {
            None => Some("自动扣款账户已不存在，请重新配置".to_string()),
            Some(account) if account.currency != item.currency => {
                Some("自动扣款账户与订阅货币不一致，请重新配置".to_string())
            }
            Some(account) => {
                let balance = account_balances
                    .get(&account.id)
                    .copied()
                    .unwrap_or_default();
                let available = if matches!(account.kind.as_str(), "credit_card" | "credit_service")
                {
                    let limit = details
                        .get(&account.id)
                        .map(|detail| crypto::decrypt_cents(&dek, &detail.credit_limit))
                        .unwrap_or_default();
                    balance.saturating_add(limit)
                } else {
                    balance
                };
                (available < amount).then(|| {
                    let label = if matches!(account.kind.as_str(), "credit_card" | "credit_service")
                    {
                        "可用额度"
                    } else {
                        "余额"
                    };
                    format!(
                        "{}的{label}仅有 {}，不足以支付 {}",
                        account_names.get(&account.id).cloned().unwrap_or_default(),
                        currency::format(available, &account.currency),
                        currency::format(amount, &item.currency)
                    )
                })
            }
        };
        if let Some(detail) = warning {
            auto_debit_warnings.push(AutoDebitWarning {
                title: name,
                detail,
                amount: currency::format(amount, &item.currency),
                due_at: item.expires_at.format(TIME_FMT).to_string(),
                overdue: item.expires_at < now,
            });
        }
    }
    let subscription_items = all_subscriptions.into_iter().take(6).collect();
    let subscription_annual_total =
        currency::format(subscription_annual_total_cents, &default_currency);

    let mut all_installment_reminders = Vec::new();
    let refund_context =
        crate::installment_state::RefundContext::new(&dek, &bills).map_err(err500)?;
    let mut items_by_plan: HashMap<i64, Vec<&installment_item::Model>> = HashMap::new();
    for item in &installment_items {
        items_by_plan.entry(item.plan_id).or_default().push(item);
    }
    let mut review_rows: Vec<(i64, InstallmentOverviewRow)> = Vec::new();
    let mut active_rows: Vec<(NaiveDate, i64, InstallmentOverviewRow)> = Vec::new();
    for plan in reminder_plans.values() {
        let refund = refund_context.state(&dek, plan).map_err(err500)?;
        if refund.full_refund {
            continue;
        }
        let Some(plan_currency) = account_currencies.get(&plan.account_id) else {
            continue;
        };
        let account_label = account_names
            .get(&plan.account_id)
            .cloned()
            .unwrap_or_default();
        let plan_bill = plan.bill_id.and_then(|id| reminder_bills.get(&id));
        let title = match plan_bill {
            None => "最低还款余款分期".into(),
            Some(bill) if bill.is_private => "隐私账单".into(),
            Some(bill) => {
                let category = crypto::decrypt_string(&dek, &bill.category);
                let note = crypto::decrypt_string(&dek, &bill.note);
                if note.is_empty() {
                    category
                } else {
                    format!("{category} · {note}")
                }
            }
        };
        if refund.needs_review {
            review_rows.push((
                plan.id,
                InstallmentOverviewRow {
                    title,
                    account_name: account_label,
                    period_progress: "退款后待核对".into(),
                    remaining_principal: String::new(),
                    due_at: "需核对".into(),
                    amount: String::new(),
                    url: format!("/installments/{}", plan.id),
                    overdue: true,
                    due_soon: false,
                    needs_review: true,
                },
            ));
            continue;
        }
        let plan_items = items_by_plan
            .get(&plan.id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let total_terms = plan_items.len();
        let mut next_item: Option<(&installment_item::Model, i64)> = None;
        let mut remaining_principal = 0i64;
        for item in plan_items {
            if item.paid_at.is_some() || settled_installment_items.contains(&item.id) {
                continue;
            }
            let item_total = crypto::decrypt_cents(&dek, &item.total);
            let item_principal = crypto::decrypt_cents(&dek, &item.principal);
            let effective_total = remaining_installment_items
                .get(&item.id)
                .copied()
                .unwrap_or(item_total);
            if effective_total <= 0 {
                continue;
            }
            let ordinary_paid = item_total.saturating_sub(effective_total);
            let rem_principal = item_principal.saturating_sub(ordinary_paid.min(item_principal));
            remaining_principal = remaining_principal
                .checked_add(rem_principal)
                .ok_or_else(|| err500("分期金额超出范围"))?;
            match next_item {
                Some((current, _))
                    if (current.due_date, current.sequence, current.id)
                        <= (item.due_date, item.sequence, item.id) => {}
                _ => next_item = Some((item, effective_total)),
            }
        }
        let Some((next, next_amount)) = next_item else {
            continue;
        };
        let overdue = next.due_date < today;
        let due_soon = !overdue && next.due_date <= today + Duration::days(7);
        active_rows.push((
            next.due_date,
            plan.id,
            InstallmentOverviewRow {
                title,
                account_name: account_label,
                period_progress: format!("第 {}/{total_terms} 期", next.sequence),
                remaining_principal: currency::format(remaining_principal, plan_currency),
                due_at: next.due_date.format("%Y-%m-%d").to_string(),
                amount: currency::format(next_amount, plan_currency),
                url: format!("/installments/{}", plan.id),
                overdue,
                due_soon,
                needs_review: false,
            },
        ));
    }
    review_rows.sort_unstable_by_key(|(id, _)| *id);
    active_rows.sort_unstable_by_key(|(due, id, _)| (*due, *id));
    all_installment_reminders.extend(review_rows.into_iter().map(|(_, row)| row));
    all_installment_reminders.extend(active_rows.into_iter().map(|(_, _, row)| row));
    let installment_reminder_count = all_installment_reminders.len();
    let installment_reminders = all_installment_reminders.into_iter().take(12).collect();
    let mut receivable = 0i64;
    let mut payable = 0i64;
    for (remaining_receivable, remaining_payable) in super::debts::outstanding_balances(
        &state,
        &dek,
        &debt_records,
        &account_currencies,
        &rates,
        &default_currency,
    )
    .await?
    .into_values()
    {
        receivable = receivable
            .checked_add(remaining_receivable)
            .ok_or_else(|| err500("借贷金额超出范围"))?;
        payable = payable
            .checked_add(remaining_payable)
            .ok_or_else(|| err500("借贷金额超出范围"))?;
    }

    let mut total_income = 0i64;
    let mut total_expense = 0i64;
    let mut year_income = 0i64;
    let mut year_expense = 0i64;
    let mut month_income = 0i64;
    let mut month_expense = 0i64;
    for bill in &bills {
        let native_amount = refunds.amount(&dek, bill);
        if native_amount == 0 {
            continue;
        }
        let bill_currency = account_currencies
            .get(&bill.account_id)
            .map(String::as_str)
            .unwrap_or(&default_currency);
        let amount = rates
            .convert(native_amount, bill_currency)
            .map_err(err500)?;
        let is_income = bill.kind == "income";
        let target = if is_income {
            &mut total_income
        } else {
            &mut total_expense
        };
        *target = target
            .checked_add(amount)
            .ok_or_else(|| err500("报表金额超出范围"))?;
        let date = time_zone.date(bill.happened_at);
        if date <= today && date.year() == today.year() {
            let year_target = if is_income {
                &mut year_income
            } else {
                &mut year_expense
            };
            *year_target = year_target
                .checked_add(amount)
                .ok_or_else(|| err500("报表金额超出范围"))?;
            if date.month() == today.month() {
                let month_target = if is_income {
                    &mut month_income
                } else {
                    &mut month_expense
                };
                *month_target = month_target
                    .checked_add(amount)
                    .ok_or_else(|| err500("报表金额超出范围"))?;
            }
        }
    }
    let budget_statuses = super::budgets::current_statuses(&state, &dek, time_zone).await?;
    let savings_projects = savings
        .into_iter()
        .filter_map(|project| {
            if project.status == "realized" {
                return None;
            }
            let account = accounts
                .iter()
                .find(|account| account.id == project.account_id)?;
            let saved = crypto::decrypt_cents(&dek, &project.saved_amount).max(0);
            let target = crypto::decrypt_cents(&dek, &project.target_amount);
            if target > 0 && saved >= target {
                return None;
            }
            let progress = if target > 0 {
                format!(
                    "{}%",
                    (i128::from(saved) * 100 / i128::from(target)).min(100)
                )
            } else {
                "—".into()
            };
            Some(DashboardSavings {
                name: crypto::decrypt_string(&dek, &project.name),
                account_name: crypto::decrypt_string(&dek, &account.name),
                saved: currency::format(saved, &account.currency),
                target: currency::format(target, &account.currency),
                progress,
                end_at: project
                    .end_at
                    .map(|at| at.format(TIME_FMT).to_string())
                    .unwrap_or_default(),
            })
        })
        .collect();
    let assets_without_installments = net_assets
        .checked_add(total_installment_principal)
        .ok_or_else(|| err500("资产金额超出范围"))?;
    let html = DashboardTemplate {
        account_groups,
        credit_accounts,
        auto_debit_warnings,
        net_assets: currency::format(net_assets, &default_currency),
        liquid_assets: currency::format(liquid_assets, &default_currency),
        assets_without_installments: currency::format(
            assets_without_installments,
            &default_currency,
        ),
        installment_principal_total: currency::format(
            total_installment_principal,
            &default_currency,
        ),
        has_installment_principal: total_installment_principal > 0,
        total_income: currency::format(total_income, &default_currency),
        year_income: currency::format(year_income, &default_currency),
        month_income: currency::format(month_income, &default_currency),
        total_expense: currency::format(total_expense, &default_currency),
        year_expense: currency::format(year_expense, &default_currency),
        month_expense: currency::format(month_expense, &default_currency),
        receivable: currency::format(receivable, &default_currency),
        payable: currency::format(payable, &default_currency),
        subscription_items,
        subscription_active_count,
        subscription_renew_count,
        subscription_annual_total,
        installment_reminders,
        installment_reminder_count,
        valuation_reminders,
        valuation_reminder_count,
        budget_statuses,
        installment_reconcile_needed,
        savings_projects,
    }
    .render()
    .map_err(err500)?;
    Ok(Html(html))
}

pub async fn redirect() -> Redirect {
    Redirect::to("/dashboard")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_debt_and_positive_balances_never_warn() {
        for limit in [0, 100_000] {
            for balance in [0, 10_000] {
                let amounts = credit_amounts(balance, limit);
                assert_eq!(amounts.used, 0);
                assert_eq!(amounts.usage_percent, 0);
                assert!(!amounts.danger);
            }
        }
    }

    #[test]
    fn high_usage_warns_without_changing_used_or_available_amounts() {
        let amounts = credit_amounts(-90_000, 100_000);
        assert_eq!(amounts.used, 90_000);
        assert_eq!(amounts.available, 10_000);
        assert_eq!(amounts.usage_percent, 90);
        assert!(amounts.danger);
        let comfortable = credit_amounts(-50_000, 100_000);
        assert_eq!(comfortable.available, 50_000);
        assert!(!comfortable.danger);
    }

    #[test]
    fn debt_without_a_limit_or_above_limit_warns() {
        for limit in [0, 50_000] {
            let amounts = credit_amounts(-60_000, limit);
            assert_eq!(amounts.used, 60_000);
            assert_eq!(amounts.available, 0);
            assert_eq!(amounts.usage_percent, 100);
            assert!(amounts.danger);
        }
    }

    fn model(dek: &crypto::Dek, id: i64, kind: &str, parent_id: Option<i64>) -> account::Model {
        account::Model {
            id,
            name: crypto::encrypt(dek, format!("账户{id}").as_bytes()),
            kind: kind.into(),
            currency: "CNY".into(),
            balance_offset: crypto::encrypt_cents(dek, 0),
            note: crypto::encrypt(dek, b""),
            created_at: chrono::Utc::now(),
            parent_id,
            last_calibrated_at: None,
            sms_names: crypto::encrypt(dek, b"[]"),
            transfer_fee_rate_bps: crypto::encrypt_cents(dek, 0),
        }
    }

    #[test]
    fn signed_money_and_percent_keep_direction_and_rounding() {
        assert_eq!(signed_money(12_345, "CNY").unwrap(), "+CNY 123.45");
        assert_eq!(signed_money(-12_345, "CNY").unwrap(), "-CNY 123.45");
        assert_eq!(signed_money(0, "CNY").unwrap(), "CNY 0.00");
        assert_eq!(profit_percent(20_000, 100_000), "+20%");
        assert_eq!(profit_percent(-5_000, 100_000), "-5%");
        assert_eq!(profit_percent(0, 100_000), "0%");
        assert_eq!(profit_percent(1, 3), "+33.3%");
        assert_eq!(profit_percent(1_000, 0), "");
    }

    #[test]
    fn investment_summary_uses_net_transfer_principal_and_skips_unknown_cost() {
        let dek = crypto::Dek::new([7; crypto::DEK_LEN]);
        let root = model(&dek, 1, "investment", None);
        let invested_fund = model(&dek, 2, "investment_fund", Some(1));
        let initial_fund = model(&dek, 3, "investment_fund", Some(1));
        let details = HashMap::new();

        let summary = investment_summary(
            &dek,
            &root,
            &[&invested_fund],
            &details,
            &HashMap::from([(2, 120_000)]),
            &HashMap::from([(2, 100_000)]),
        )
        .unwrap();
        assert!(summary.has_profit);
        assert_eq!(summary.profit, "+CNY 200.00");
        assert_eq!(summary.profit_percent, "+20%");
        assert_eq!(summary.excluded_fund_count, 0);

        let loss = investment_summary(
            &dek,
            &root,
            &[&invested_fund],
            &details,
            &HashMap::from([(2, 90_000)]),
            &HashMap::from([(2, 100_000)]),
        )
        .unwrap();
        assert!(loss.has_profit);
        assert!(loss.negative);
        assert_eq!(loss.profit, "-CNY 100.00");
        assert_eq!(loss.profit_percent, "-10%");

        let mixed = investment_summary(
            &dek,
            &root,
            &[&invested_fund, &initial_fund],
            &details,
            &HashMap::from([(2, 120_000), (3, 50_000)]),
            &HashMap::from([(2, 100_000)]),
        )
        .unwrap();
        assert!(mixed.has_profit);
        assert_eq!(mixed.profit, "+CNY 200.00");
        assert_eq!(mixed.excluded_fund_count, 1);
        assert!(!mixed.funds[1].has_profit);
        assert_eq!(mixed.funds[1].profit, "—");

        let unknown = investment_summary(
            &dek,
            &root,
            &[&initial_fund],
            &details,
            &HashMap::from([(3, 50_000)]),
            &HashMap::new(),
        )
        .unwrap();
        assert!(!unknown.has_profit);
        assert_eq!(unknown.profit, "—");
    }

    #[test]
    fn liquid_balance_excludes_investments_savings_freeze_and_credit_debt() {
        assert_eq!(liquid_balance("bank", 1_000_000, 200_000), 800_000);
        assert_eq!(liquid_balance("payment", 150_000, 200_000), 0);
        assert_eq!(liquid_balance("stored_value", 50_000, 0), 50_000);
        assert_eq!(liquid_balance("investment", 500_000, 0), 0);
        assert_eq!(liquid_balance("credit_card", -120_000, 0), 0);
        assert_eq!(liquid_balance("credit_card", 30_000, 0), 30_000);
        assert_eq!(liquid_balance("credit_service", -80_000, 0), 0);
    }
}
