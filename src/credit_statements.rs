use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{NaiveDate, NaiveDateTime};

use crate::{
    credit_dates::{
        installment_billing_close, is_before_statement_close, next_billing_close,
        statement_dates_at, BillingCutoff,
    },
    crypto,
    entity::{
        account, account_detail, balance_adjustment, bill, debt_record, installment_item,
        installment_plan, transfer,
    },
    handlers::{transfer_to_cents, ClientTimeZone},
};

pub(crate) struct Ledger<'a> {
    pub bills: &'a [bill::Model],
    pub transfers: &'a [transfer::Model],
    pub debts: &'a [debt_record::Model],
    pub adjustments: &'a [balance_adjustment::Model],
    pub plans: &'a HashMap<i64, installment_plan::Model>,
    pub items: &'a [installment_item::Model],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DueAmount {
    pub due_date: NaiveDate,
    /// 本期已出账原应还普通消费（扣除出账前同笔退款及余额转分期后）
    pub billed_ordinary: i64,
    /// 本期已出账分期原应还月供（含已还与未还）
    pub billed_installment: i64,
    /// 本期已出账原应还合计
    pub billed_total: i64,
    /// 本期普通消费已还/出账后退款冲抵金额
    pub paid_ordinary: i64,
    /// 本期分期已还月供合计
    pub paid_installment: i64,
    /// 本期已还合计
    pub paid_total: i64,
    /// 本期剩余未还普通消费
    pub ordinary: i64,
    /// 本期剩余未还分期月供
    pub installment: i64,
    /// 本期剩余未还合计
    pub total: i64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Statement {
    /// 未出账普通消费原额（扣除出账前同笔退款后）
    pub unbilled_gross: i64,
    /// 未出账普通消费已还/预付款抵扣金额
    pub unbilled_paid: i64,
    /// 未出账普通消费剩余净额
    pub unbilled: i64,
    /// 下一期待出账分期原应还月供（含已提前还与未还）
    pub unbilled_installment_billed: i64,
    /// 下一期待出账分期已提前还月供
    pub unbilled_installment_paid: i64,
    /// 下一期待出账分期剩余未还月供
    pub unbilled_installment: i64,
    /// 抵扣全部普通欠款后的剩余预付款/溢缴款
    pub prepayment: i64,
    /// 所有未还分期的剩余本金合计（含待核对分期剩余本金）
    pub installment_principal: i64,
    pub next_installment: Option<DueAmount>,
    /// 所有尚有剩余应还的已出账账期（按 due_date 升序）
    pub due: Vec<DueAmount>,
    /// 当前还款期内（close <= today <= due_date）最近一期已还清的账单
    pub latest_settled_due: Option<DueAmount>,
    /// 未在分期表标记 paid、但已由普通还款/入账全额冲抵的已出账分期期次 ID
    pub ordinary_settled_installment_items: HashSet<i64>,
    /// 未在分期表标记 paid、但已由普通还款/入账部分冲抵后的剩余应还金额（item_id -> remaining_cents）
    pub ordinary_installment_remaining: HashMap<i64, i64>,
    pub has_adjustments: bool,
    pub has_future_entries: bool,
}

impl Statement {
    pub(crate) fn due_total(&self) -> Result<i64, String> {
        self.due
            .iter()
            .try_fold(0i64, |total, due| add(total, due.total))
    }

    pub(crate) fn due_ordinary_total(&self) -> Result<i64, String> {
        self.due
            .iter()
            .try_fold(0i64, |total, due| add(total, due.ordinary))
    }

    pub(crate) fn due_installment_total(&self) -> Result<i64, String> {
        self.due
            .iter()
            .try_fold(0i64, |total, due| add(total, due.installment))
    }

    pub(crate) fn due_billed_total(&self) -> Result<i64, String> {
        self.due
            .iter()
            .try_fold(0i64, |total, due| add(total, due.billed_total))
    }

    pub(crate) fn due_paid_total(&self) -> Result<i64, String> {
        self.due
            .iter()
            .try_fold(0i64, |total, due| add(total, due.paid_total))
    }

    pub(crate) fn ordinary_total(&self) -> Result<i64, String> {
        self.due
            .iter()
            .try_fold(self.unbilled, |total, due| add(total, due.ordinary))
    }

    pub(crate) fn unbilled_total(&self) -> Result<i64, String> {
        add(self.unbilled, self.unbilled_installment)
    }

    pub(crate) fn unbilled_paid_total(&self) -> Result<i64, String> {
        add(self.unbilled_paid, self.unbilled_installment_paid)
    }
}

fn overflow() -> String {
    "信用账单金额超出范围".into()
}

fn add(left: i64, right: i64) -> Result<i64, String> {
    left.checked_add(right).ok_or_else(overflow)
}

fn sub(left: i64, right: i64) -> Result<i64, String> {
    left.checked_sub(right).ok_or_else(overflow)
}

fn signed(amount: i64, incoming: bool) -> Result<i64, String> {
    if incoming {
        Ok(amount)
    } else {
        amount.checked_neg().ok_or_else(overflow)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EventKind {
    Ordinary,
    OrdinaryOutflow,
    InstallmentRefund(i64),
    OrdinaryRefund(i64),
    Reclassification,
    InternalOffset,
}

struct Event {
    happened_at: NaiveDateTime,
    source: u8,
    id: i64,
    bill_id: Option<i64>,
    delta: i64,
    kind: EventKind,
}

struct DebitEntry {
    bill_id: Option<i64>,
    close: NaiveDate,
    due_date: NaiveDate,
    billed: i64,
    paid: i64,
    remaining: i64,
    is_internal_offset: bool,
}

struct PeriodBucket {
    close_date: NaiveDate,
    amount: DueAmount,
}

fn merge_period_ordinary(
    periods: &mut BTreeMap<NaiveDate, PeriodBucket>,
    close: NaiveDate,
    due_date: NaiveDate,
    billed: i64,
    paid: i64,
    remaining: i64,
) -> Result<(), String> {
    let bucket = periods.entry(due_date).or_insert_with(|| PeriodBucket {
        close_date: close,
        amount: DueAmount {
            due_date,
            billed_ordinary: 0,
            billed_installment: 0,
            billed_total: 0,
            paid_ordinary: 0,
            paid_installment: 0,
            paid_total: 0,
            ordinary: 0,
            installment: 0,
            total: 0,
        },
    });
    if close > bucket.close_date {
        bucket.close_date = close;
    }
    bucket.amount.billed_ordinary = add(bucket.amount.billed_ordinary, billed)?;
    bucket.amount.paid_ordinary = add(bucket.amount.paid_ordinary, paid)?;
    bucket.amount.ordinary = add(bucket.amount.ordinary, remaining)?;
    bucket.amount.billed_total = add(
        bucket.amount.billed_ordinary,
        bucket.amount.billed_installment,
    )?;
    bucket.amount.paid_total = add(bucket.amount.paid_ordinary, bucket.amount.paid_installment)?;
    bucket.amount.total = add(bucket.amount.ordinary, bucket.amount.installment)?;
    Ok(())
}

fn merge_period_installment(
    periods: &mut BTreeMap<NaiveDate, PeriodBucket>,
    close: NaiveDate,
    due_date: NaiveDate,
    billed: i64,
    paid: i64,
    remaining: i64,
) -> Result<(), String> {
    let bucket = periods.entry(due_date).or_insert_with(|| PeriodBucket {
        close_date: close,
        amount: DueAmount {
            due_date,
            billed_ordinary: 0,
            billed_installment: 0,
            billed_total: 0,
            paid_ordinary: 0,
            paid_installment: 0,
            paid_total: 0,
            ordinary: 0,
            installment: 0,
            total: 0,
        },
    });
    if close > bucket.close_date {
        bucket.close_date = close;
    }
    bucket.amount.billed_installment = add(bucket.amount.billed_installment, billed)?;
    bucket.amount.paid_installment = add(bucket.amount.paid_installment, paid)?;
    bucket.amount.installment = add(bucket.amount.installment, remaining)?;
    bucket.amount.billed_total = add(
        bucket.amount.billed_ordinary,
        bucket.amount.billed_installment,
    )?;
    bucket.amount.paid_total = add(bucket.amount.paid_ordinary, bucket.amount.paid_installment)?;
    bucket.amount.total = add(bucket.amount.ordinary, bucket.amount.installment)?;
    Ok(())
}

/// 只生成估算快照，不修改账户余额、分期状态或流水。
pub(crate) fn calculate(
    account: &account::Model,
    detail: Option<&account_detail::Model>,
    ledger: &Ledger<'_>,
    dek: &crypto::Dek,
    time_zone: ClientTimeZone,
    today: NaiveDate,
) -> Result<Statement, String> {
    let mut statement = Statement::default();
    let installment_bills: HashMap<i64, &installment_plan::Model> = ledger
        .plans
        .values()
        .filter(|plan| plan.account_id == account.id && plan.deleted_at.is_none())
        .filter_map(|plan| plan.bill_id.map(|bill_id| (bill_id, plan)))
        .collect();
    let item_is_paid = |item: &installment_item::Model| {
        item.paid_at
            .is_some_and(|paid| time_zone.date(paid.naive_utc()) <= today)
    };
    let principal_transfers: HashSet<i64> = ledger
        .items
        .iter()
        .filter(|item| {
            item_is_paid(item)
                && ledger
                    .plans
                    .get(&item.plan_id)
                    .is_some_and(|plan| plan.account_id == account.id && plan.deleted_at.is_none())
        })
        .filter_map(|item| item.principal_transfer_id)
        .collect();
    let mut eligible_installment_bills = HashSet::new();
    let mut events = Vec::new();
    let refund_context = crate::installment_state::RefundContext::new(
        dek,
        ledger
            .bills
            .iter()
            .filter(|bill| bill.account_id == account.id),
    )?;
    let mut paid_principal = HashMap::<i64, i64>::new();
    for item in ledger.items.iter() {
        let Some(plan) = ledger.plans.get(&item.plan_id) else {
            continue;
        };
        if plan.account_id != account.id || plan.deleted_at.is_some() {
            continue;
        }
        if let Some(paid_at) = item.paid_at {
            if time_zone.date(paid_at.naive_utc()) <= today {
                let amount = paid_principal.entry(item.plan_id).or_default();
                *amount = add(*amount, crypto::decrypt_cents(dek, &item.principal))?;
            } else {
                statement.has_future_entries = true;
            }
        }
    }
    let mut original_principals = HashMap::new();
    let mut installment_bill_times = HashMap::new();
    let mut refund_capacity = HashMap::new();
    let mut eligible_statement_plans = HashSet::new();

    for bill in ledger
        .bills
        .iter()
        .filter(|bill| bill.account_id == account.id)
    {
        if time_zone.date(bill.happened_at) > today {
            statement.has_future_entries = true;
            continue;
        }
        if let Some(plan) = installment_bills.get(&bill.id) {
            eligible_installment_bills.insert(bill.id);
            let principal = crypto::decrypt_cents(dek, &bill.amount);
            original_principals.insert(bill.id, principal);
            installment_bill_times.insert(bill.id, bill.happened_at);
            refund_capacity.insert(
                bill.id,
                sub(
                    principal,
                    paid_principal.get(&plan.id).copied().unwrap_or(0),
                )?
                .max(0),
            );
            continue;
        }
        let kind = match bill.refund_of_bill_id {
            Some(id) if installment_bills.contains_key(&id) => EventKind::InstallmentRefund(id),
            Some(id) => EventKind::OrdinaryRefund(id),
            None => EventKind::Ordinary,
        };
        events.push(Event {
            happened_at: bill.happened_at,
            source: 1,
            id: bill.id,
            bill_id: (bill.kind == "expense").then_some(bill.id),
            delta: signed(
                crypto::decrypt_cents(dek, &bill.amount),
                bill.kind == "income",
            )?,
            kind,
        });
    }
    let mut incoming_transfers_by_id = HashMap::new();
    for transfer in ledger.transfers.iter().filter(|transfer| {
        transfer.from_account_id == account.id || transfer.to_account_id == account.id
    }) {
        if time_zone.date(transfer.happened_at) > today {
            statement.has_future_entries = true;
            continue;
        }
        if transfer.to_account_id == account.id {
            incoming_transfers_by_id.insert(transfer.id, transfer);
        }
        if principal_transfers.contains(&transfer.id) {
            continue;
        }
        let incoming = transfer.to_account_id == account.id;
        let delta = if incoming {
            transfer_to_cents(dek, transfer)
        } else {
            signed(crypto::decrypt_cents(dek, &transfer.amount), false)?
        };
        events.push(Event {
            happened_at: transfer.happened_at,
            source: 2,
            id: transfer.id,
            bill_id: None,
            delta,
            kind: if incoming {
                EventKind::Ordinary
            } else {
                EventKind::OrdinaryOutflow
            },
        });
    }
    for debt in ledger
        .debts
        .iter()
        .filter(|debt| debt.account_id == account.id)
    {
        if time_zone.date(debt.happened_at) > today {
            statement.has_future_entries = true;
            continue;
        }
        events.push(Event {
            happened_at: debt.happened_at,
            source: 3,
            id: debt.id,
            bill_id: None,
            delta: signed(
                crypto::decrypt_cents(dek, &debt.amount),
                matches!(debt.kind.as_str(), "borrow" | "repayment_received"),
            )?,
            kind: EventKind::Ordinary,
        });
    }

    // 当前 offset 已包含所有审计差额；先逆推出初始值，再按审计发生时间重放。
    // 即使审计发生在未来，也必须先从 offset 中扣除，之后不将其计入今日估算。
    let mut adjustment_sum = 0;
    let mut adjusted_item_ids = HashSet::new();
    for adjustment in ledger
        .adjustments
        .iter()
        .filter(|item| item.account_id == account.id)
    {
        statement.has_adjustments = true;
        let delta = sub(
            crypto::decrypt_cents(dek, &adjustment.to_balance),
            crypto::decrypt_cents(dek, &adjustment.from_balance),
        )?;
        adjustment_sum = add(adjustment_sum, delta)?;
        if time_zone.date(adjustment.happened_at) > today {
            statement.has_future_entries = true;
            continue;
        }
        // Installment amount edits already change installment principal; the
        // matching offset adjustment must not also become ordinary debt.
        if let Some(item_id) = adjustment.installment_item_id {
            adjusted_item_ids.insert(item_id);
            continue;
        }
        events.push(Event {
            happened_at: adjustment.happened_at,
            source: 4,
            id: adjustment.id,
            bill_id: None,
            delta,
            kind: EventKind::Ordinary,
        });
    }
    let initial_offset = sub(
        crypto::decrypt_cents(dek, &account.balance_offset),
        adjustment_sum,
    )?;
    if initial_offset != 0 {
        statement.has_adjustments = true;
        let happened_at = account.created_at.naive_utc();
        if time_zone.date(happened_at) > today {
            statement.has_future_entries = true;
        } else {
            events.push(Event {
                happened_at,
                source: 0,
                id: account.id,
                bill_id: None,
                delta: initial_offset,
                kind: EventKind::Ordinary,
            });
        }
    }
    for plan in ledger.plans.values().filter(|plan| {
        plan.account_id == account.id && plan.bill_id.is_none() && plan.deleted_at.is_none()
    }) {
        let converted_at = plan.converted_at.ok_or("余额分期缺少转换时间")?;
        if time_zone.date(converted_at) > today {
            statement.has_future_entries = true;
            continue;
        }
        let principal = crypto::decrypt_string(dek, &plan.principal)
            .parse::<i64>()
            .map_err(|_| "余额分期本金无效")?;
        if principal <= 0 {
            return Err("余额分期本金必须大于 0".into());
        }
        eligible_statement_plans.insert(plan.id);
        events.push(Event {
            happened_at: converted_at,
            source: 5,
            id: plan.id,
            bill_id: None,
            delta: principal,
            kind: EventKind::Reclassification,
        });
    }

    // 配平已还分期与真实资金流水的差额：
    // 1. 已还期次若修改过金额，实际本金转账与期次本金的差额回归普通事件流；
    // 2. 存量核对标记为已还但无本金转账的期次，把本金作为内部配平项放回事件流以抵消对应的普通还款，
    //    不计入普通账单应还/已还；若账户确实未还过该笔本金，剩余额仍会在未出账普通消费中体现。
    for item in ledger.items.iter().filter(|item| item_is_paid(item)) {
        let Some(plan) = ledger.plans.get(&item.plan_id) else {
            continue;
        };
        if plan.account_id != account.id || plan.deleted_at.is_some() {
            continue;
        }
        let plan_eligible = match plan.bill_id {
            Some(id) => eligible_installment_bills.contains(&id),
            None => eligible_statement_plans.contains(&plan.id),
        };
        if !plan_eligible {
            continue;
        }
        let item_principal = crypto::decrypt_cents(dek, &item.principal);
        if let Some(transfer_id) = item.principal_transfer_id {
            if let Some(transfer) = incoming_transfers_by_id.get(&transfer_id) {
                let actual = transfer_to_cents(dek, transfer);
                let diff = sub(actual, item_principal)?;
                if diff != 0 {
                    events.push(Event {
                        happened_at: transfer.happened_at,
                        source: 6,
                        id: item.id,
                        bill_id: None,
                        delta: diff,
                        kind: EventKind::InternalOffset,
                    });
                }
            }
        } else if item_principal > 0 && !adjusted_item_ids.contains(&item.id) {
            let close = installment_billing_close(item.due_date, detail)?;
            let origin = plan
                .bill_id
                .and_then(|id| installment_bill_times.get(&id).copied())
                .or(plan.converted_at)
                .unwrap_or_else(|| item.paid_at.expect("paid item").naive_utc());
            let happened_at = if close <= today {
                close
                    .and_hms_opt(0, 0, 0)
                    .expect("有效日期时间")
                    .max(origin)
            } else {
                origin
            };
            events.push(Event {
                happened_at,
                source: 1,
                id: item.id,
                bill_id: None,
                delta: signed(item_principal, false)?,
                kind: EventKind::InternalOffset,
            });
        }
    }

    let mut active_plans = HashSet::new();
    for plan in ledger.plans.values().filter(|plan| {
        plan.account_id == account.id
            && plan.deleted_at.is_none()
            && match plan.bill_id {
                Some(id) => eligible_installment_bills.contains(&id),
                None => eligible_statement_plans.contains(&plan.id),
            }
    }) {
        let refund = refund_context.state(dek, plan)?;
        if refund.full_refund {
            continue;
        }
        if refund.needs_review {
            let principal = if plan.principal.is_empty() {
                plan.bill_id
                    .and_then(|id| original_principals.get(&id).copied())
                    .ok_or("分期原始本金不存在")?
            } else {
                crypto::decrypt_string(dek, &plan.principal)
                    .parse::<i64>()
                    .map_err(|_| "分期本金无效")?
            };
            let unpaid = sub(
                sub(
                    principal,
                    paid_principal.get(&plan.id).copied().unwrap_or(0),
                )?,
                refund.refunded,
            )?
            .max(0);
            statement.installment_principal = add(statement.installment_principal, unpaid)?;
            continue;
        }
        active_plans.insert(plan.id);
    }

    struct UnpaidDueInstallment {
        item_id: i64,
        origin: NaiveDateTime,
        due_date: NaiveDate,
        plan_id: i64,
        sequence: i32,
        remaining: i64,
        paid: i64,
    }
    let mut unpaid_due_installments = Vec::new();
    for item in ledger.items.iter() {
        let Some(plan) = ledger.plans.get(&item.plan_id) else {
            continue;
        };
        if !active_plans.contains(&plan.id) || item_is_paid(item) {
            continue;
        }
        let total = crypto::decrypt_cents(dek, &item.total);
        if total <= 0 {
            continue;
        }
        let close = installment_billing_close(item.due_date, detail)?;
        if close <= today {
            let origin = plan
                .bill_id
                .and_then(|id| installment_bill_times.get(&id).copied())
                .or(plan.converted_at)
                .unwrap_or(NaiveDateTime::MIN);
            unpaid_due_installments.push(UnpaidDueInstallment {
                item_id: item.id,
                origin,
                due_date: item.due_date,
                plan_id: plan.id,
                sequence: item.sequence,
                remaining: total,
                paid: 0,
            });
        }
    }
    unpaid_due_installments
        .sort_unstable_by_key(|item| (item.due_date, item.plan_id, item.sequence, item.item_id));

    // 同一 UTC 时间使用固定来源顺序和主键，数据库返回顺序不影响 FIFO。
    let billing_cutoff = BillingCutoff::resolve(&account.kind, detail)?;
    events.sort_unstable_by_key(|event| (event.happened_at, event.source, event.id));
    let mut entries: Vec<DebitEntry> = Vec::new();
    let mut fifo_cursor = 0usize;
    let mut prepayment = 0;
    for event in events {
        if event.delta >= 0 {
            let mut credit = event.delta;
            match event.kind {
                EventKind::InstallmentRefund(original) => {
                    let capacity = refund_capacity.entry(original).or_default();
                    let absorbed = credit.min(*capacity);
                    *capacity = sub(*capacity, absorbed)?;
                    credit = sub(credit, absorbed)?;
                }
                EventKind::OrdinaryRefund(original) => {
                    let refund_local = time_zone.local_datetime(event.happened_at).naive_local();
                    if let Some(entry) = entries
                        .iter_mut()
                        .find(|entry| entry.bill_id == Some(original))
                    {
                        if is_before_statement_close(refund_local, entry.close, billing_cutoff) {
                            // 出账前同笔退款直接冲减该笔原消费，避免跨期错误抵扣上期账单。
                            let cut_rem = credit.min(entry.remaining);
                            entry.remaining = sub(entry.remaining, cut_rem)?;
                            entry.billed = sub(entry.billed, cut_rem)?;
                            credit = sub(credit, cut_rem)?;
                            if credit > 0 && entry.paid > 0 {
                                // 释放此前已预抵扣在该笔消费上的预付款/还款，重新进入后续分配。
                                let cut_paid = credit.min(entry.paid);
                                entry.billed = sub(entry.billed, cut_paid)?;
                                entry.paid = sub(entry.paid, cut_paid)?;
                            }
                        } else {
                            // 出账后同笔退款保留已出账原额，计入该笔所属账期的已还/冲抵。
                            let paid = credit.min(entry.remaining);
                            entry.remaining = sub(entry.remaining, paid)?;
                            entry.paid = add(entry.paid, paid)?;
                            credit = sub(credit, paid)?;
                        }
                    }
                }
                _ => {}
            }
            let is_reclassification = event.kind == EventKind::Reclassification;
            let can_offset_installment =
                !is_reclassification && event.kind != EventKind::InternalOffset;
            if !can_offset_installment {
                let mut index = fifo_cursor;
                while credit > 0 && index < entries.len() {
                    if entries[index].remaining == 0 {
                        index += 1;
                        continue;
                    }
                    let applied = credit.min(entries[index].remaining);
                    entries[index].remaining = sub(entries[index].remaining, applied)?;
                    if !entries[index].is_internal_offset {
                        if is_reclassification {
                            entries[index].billed = sub(entries[index].billed, applied)?;
                        } else {
                            entries[index].paid = add(entries[index].paid, applied)?;
                        }
                    }
                    credit = sub(credit, applied)?;
                    if entries[index].remaining == 0 {
                        index += 1;
                    }
                }
            } else {
                // 先按账期冲抵已出账普通消费与已出账未还分期，避免普通还款（含分笔还款或校准入账）
                // 跳过已出账分期直接冲减下期未出账普通消费。
                let mut index = fifo_cursor;
                while credit > 0 && index < entries.len() {
                    if entries[index].remaining == 0 {
                        index += 1;
                        continue;
                    }
                    if entries[index].close > today {
                        index += 1;
                        continue;
                    }
                    let entry_due = entries[index].due_date;
                    for inst in unpaid_due_installments.iter_mut() {
                        if credit == 0 {
                            break;
                        }
                        if inst.due_date >= entry_due {
                            break;
                        }
                        if inst.remaining == 0 || event.happened_at < inst.origin {
                            continue;
                        }
                        let applied = credit.min(inst.remaining);
                        inst.remaining = sub(inst.remaining, applied)?;
                        inst.paid = add(inst.paid, applied)?;
                        credit = sub(credit, applied)?;
                    }
                    if credit == 0 {
                        break;
                    }
                    let applied = credit.min(entries[index].remaining);
                    entries[index].remaining = sub(entries[index].remaining, applied)?;
                    if !entries[index].is_internal_offset {
                        entries[index].paid = add(entries[index].paid, applied)?;
                    }
                    credit = sub(credit, applied)?;
                    if entries[index].remaining == 0 {
                        index += 1;
                    }
                }
                for inst in unpaid_due_installments.iter_mut() {
                    if credit == 0 {
                        break;
                    }
                    if inst.remaining == 0 || event.happened_at < inst.origin {
                        continue;
                    }
                    let applied = credit.min(inst.remaining);
                    inst.remaining = sub(inst.remaining, applied)?;
                    inst.paid = add(inst.paid, applied)?;
                    credit = sub(credit, applied)?;
                }
                let mut index = fifo_cursor;
                while credit > 0 && index < entries.len() {
                    if entries[index].remaining == 0 {
                        index += 1;
                        continue;
                    }
                    let applied = credit.min(entries[index].remaining);
                    entries[index].remaining = sub(entries[index].remaining, applied)?;
                    if !entries[index].is_internal_offset {
                        entries[index].paid = add(entries[index].paid, applied)?;
                    }
                    credit = sub(credit, applied)?;
                    if entries[index].remaining == 0 {
                        index += 1;
                    }
                }
            }
            while fifo_cursor < entries.len() && entries[fifo_cursor].remaining == 0 {
                fifo_cursor += 1;
            }
            prepayment = add(prepayment, credit)?;
        } else {
            let amount = signed(event.delta, false)?;
            let prepaid = prepayment.min(amount);
            prepayment = sub(prepayment, prepaid)?;
            let remaining = sub(amount, prepaid)?;
            // 信用卡溢缴款转出仅消耗预付款，不虚增账单应还/已还；仅历史透支转出计入欠款。
            if event.kind == EventKind::OrdinaryOutflow && remaining == 0 {
                continue;
            }
            let local_at = time_zone.local_datetime(event.happened_at).naive_local();
            let (close, due_date) = statement_dates_at(local_at, &account.kind, detail)?;
            let is_internal_offset = event.kind == EventKind::InternalOffset;
            let (billed, paid) = if is_internal_offset {
                (0, 0)
            } else if event.kind == EventKind::OrdinaryOutflow {
                (remaining, 0)
            } else {
                (amount, prepaid)
            };
            entries.push(DebitEntry {
                bill_id: event.bill_id,
                close,
                due_date,
                billed,
                paid,
                remaining,
                is_internal_offset,
            });
            // 保持原溢出检查语义：所有未偿还普通欠款合计不得溢出 i64。
        }
    }

    let mut periods = BTreeMap::new();
    let mut outstanding_total = 0i64;
    for entry in entries {
        outstanding_total = add(outstanding_total, entry.remaining)?;
        if entry.is_internal_offset {
            if entry.remaining > 0 {
                statement.unbilled_gross = add(statement.unbilled_gross, entry.remaining)?;
                statement.unbilled = add(statement.unbilled, entry.remaining)?;
            }
            continue;
        }
        if entry.close <= today {
            if entry.billed > 0 || entry.paid > 0 || entry.remaining > 0 {
                merge_period_ordinary(
                    &mut periods,
                    entry.close,
                    entry.due_date,
                    entry.billed,
                    entry.paid,
                    entry.remaining,
                )?;
            }
        } else {
            statement.unbilled_gross = add(statement.unbilled_gross, entry.billed)?;
            statement.unbilled_paid = add(statement.unbilled_paid, entry.paid)?;
            statement.unbilled = add(statement.unbilled, entry.remaining)?;
        }
    }
    let _ = outstanding_total;
    statement.prepayment = prepayment;

    let unpaid_due_offsets: HashMap<i64, (i64, i64)> = unpaid_due_installments
        .into_iter()
        .map(|item| (item.item_id, (item.paid, item.remaining)))
        .collect();
    let next_close = next_billing_close(today, detail)?;
    for item in ledger.items.iter() {
        let Some(plan) = ledger.plans.get(&item.plan_id) else {
            continue;
        };
        if !active_plans.contains(&plan.id) {
            continue;
        }
        let is_paid = item_is_paid(item);
        let item_principal = crypto::decrypt_cents(dek, &item.principal);
        let total = crypto::decrypt_cents(dek, &item.total);
        let (ordinary_paid, effective_remaining) = if is_paid {
            (0, 0)
        } else if let Some(&(paid, remaining)) = unpaid_due_offsets.get(&item.id) {
            (paid, remaining)
        } else {
            (0, total)
        };
        if !is_paid {
            let remaining_principal = sub(item_principal, ordinary_paid.min(item_principal))?;
            statement.installment_principal =
                add(statement.installment_principal, remaining_principal)?;
            if ordinary_paid > 0 {
                if effective_remaining == 0 {
                    statement.ordinary_settled_installment_items.insert(item.id);
                } else {
                    statement
                        .ordinary_installment_remaining
                        .insert(item.id, effective_remaining);
                }
            }
        }
        if total == 0 {
            continue;
        }
        let close = installment_billing_close(item.due_date, detail)?;
        if close <= today {
            let paid_amount = if is_paid { total } else { ordinary_paid };
            merge_period_installment(
                &mut periods,
                close,
                item.due_date,
                total,
                paid_amount,
                effective_remaining,
            )?;
        } else if close == next_close {
            statement.unbilled_installment_billed =
                add(statement.unbilled_installment_billed, total)?;
            if is_paid {
                statement.unbilled_installment_paid =
                    add(statement.unbilled_installment_paid, total)?;
            } else {
                statement.unbilled_installment = add(statement.unbilled_installment, total)?;
            }
        }
        if !is_paid && effective_remaining > 0 {
            match statement.next_installment.as_mut() {
                Some(next) if next.due_date == item.due_date => {
                    next.billed_installment = add(next.billed_installment, total)?;
                    next.billed_total = next.billed_installment;
                    next.installment = add(next.installment, effective_remaining)?;
                    next.total = next.installment;
                }
                Some(next) if next.due_date < item.due_date => {}
                _ => {
                    statement.next_installment = Some(DueAmount {
                        due_date: item.due_date,
                        billed_ordinary: 0,
                        billed_installment: total,
                        billed_total: total,
                        paid_ordinary: 0,
                        paid_installment: ordinary_paid,
                        paid_total: ordinary_paid,
                        ordinary: 0,
                        installment: effective_remaining,
                        total: effective_remaining,
                    });
                }
            }
        }
    }
    let mut latest_settled: Option<DueAmount> = None;
    for bucket in periods.into_values() {
        if bucket.amount.total > 0 {
            statement.due.push(bucket.amount);
        } else if bucket.amount.billed_total > 0
            && bucket.close_date <= today
            && today <= bucket.amount.due_date
        {
            latest_settled = Some(bucket.amount);
        }
    }
    statement.latest_settled_due = latest_settled;
    Ok(statement)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(value: &str) -> NaiveDate {
        NaiveDate::parse_from_str(value, "%Y-%m-%d").unwrap()
    }

    fn time(value: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    struct Fixture {
        dek: crypto::Dek,
        account: account::Model,
        detail: account_detail::Model,
        bills: Vec<bill::Model>,
        transfers: Vec<transfer::Model>,
        debts: Vec<debt_record::Model>,
        adjustments: Vec<balance_adjustment::Model>,
        plans: HashMap<i64, installment_plan::Model>,
        items: Vec<installment_item::Model>,
    }

    impl Fixture {
        fn new(billing_day: i32, repayment_day: i32) -> Self {
            let dek = crypto::Dek::new([7; crypto::DEK_LEN]);
            Self {
                account: account::Model {
                    id: 1,
                    name: String::new(),
                    kind: "credit_card".into(),
                    currency: "CNY".into(),
                    balance_offset: crypto::encrypt_cents(&dek, 0),
                    note: String::new(),
                    created_at: time("2026-01-01 00:00:00").and_utc(),
                    parent_id: None,
                    last_calibrated_at: None,
                    sms_names: String::new(),
                    transfer_fee_rate_bps: String::new(),
                    is_transit_card: false,
                },
                detail: account_detail::Model {
                    account_id: 1,
                    card_number: String::new(),
                    account_username: String::new(),
                    credit_limit: String::new(),
                    billing_day,
                    pending_billing_day: None,
                    billing_day_effective_on: None,
                    repayment_day,
                    billing_cutoff_mode: String::new(),
                    billing_cutoff_time: String::new(),
                },
                dek,
                bills: Vec::new(),
                transfers: Vec::new(),
                debts: Vec::new(),
                adjustments: Vec::new(),
                plans: HashMap::new(),
                items: Vec::new(),
            }
        }

        fn bill(&mut self, id: i64, when: &str, kind: &str, cents: i64) {
            self.bills.push(bill::Model {
                id,
                account_id: 1,
                kind: kind.into(),
                amount: crypto::encrypt_cents(&self.dek, cents),
                category: String::new(),
                category_id: None,
                is_food: false,
                is_private: false,
                refund_of_bill_id: None,
                is_aa: false,
                aa_of_bill_id: None,
                note: String::new(),
                happened_at: time(when),
                created_at: time(when).and_utc(),
            });
        }

        fn transfer(&mut self, id: i64, when: &str, incoming: bool, cents: i64, received: i64) {
            self.transfers.push(transfer::Model {
                id,
                from_account_id: if incoming { 2 } else { 1 },
                to_account_id: if incoming { 1 } else { 2 },
                amount: crypto::encrypt_cents(&self.dek, cents),
                to_amount: crypto::encrypt_cents(&self.dek, received),
                fee_rate_bps: String::new(),
                fee_amount: String::new(),
                fee_bill_id: None,
                kind: "transfer".into(),
                note: String::new(),
                happened_at: time(when),
                created_at: time(when).and_utc(),
            });
        }

        fn debt(&mut self, id: i64, when: &str, kind: &str, cents: i64) {
            self.debts.push(debt_record::Model {
                id,
                person_id: 1,
                account_id: 1,
                kind: kind.into(),
                amount: crypto::encrypt_cents(&self.dek, cents),
                note: String::new(),
                happened_at: time(when),
                created_at: time(when).and_utc(),
            });
        }

        fn adjustment(&mut self, id: i64, when: &str, from: i64, to: i64) {
            self.adjustments.push(balance_adjustment::Model {
                id,
                account_id: 1,
                from_balance: crypto::encrypt_cents(&self.dek, from),
                to_balance: crypto::encrypt_cents(&self.dek, to),
                installment_item_id: None,
                happened_at: time(when),
                created_at: time(when).and_utc(),
            });
        }

        fn plan(&mut self, id: i64, bill_id: i64, first_due: &str) {
            self.plans.insert(
                id,
                installment_plan::Model {
                    id,
                    bill_id: Some(bill_id),
                    account_id: 1,
                    term_months: 3,
                    method: "flat".into(),
                    annual_rate_bps: crypto::encrypt_cents(&self.dek, 1200),
                    fee: crypto::encrypt_cents(&self.dek, 900),
                    first_due_date: date(first_due),
                    created_at: time("2026-01-01 00:00:00").and_utc(),
                    principal: String::new(),
                    repayment_transfer_id: None,
                    converted_at: None,
                    refund_reviewed_amount: String::new(),
                    deleted_at: None,
                },
            );
        }

        fn item(
            &mut self,
            id: i64,
            plan_id: i64,
            due: &str,
            principal: i64,
            interest: i64,
            fee: i64,
        ) {
            self.items.push(installment_item::Model {
                id,
                plan_id,
                sequence: id as i32,
                due_date: date(due),
                principal: crypto::encrypt_cents(&self.dek, principal),
                interest: crypto::encrypt_cents(&self.dek, interest),
                fee: crypto::encrypt_cents(&self.dek, fee),
                total: crypto::encrypt_cents(&self.dek, principal + interest + fee),
                paid_at: None,
                repayment_account_id: None,
                principal_transfer_id: None,
                charge_bill_id: None,
                bill_adjusted: false,
                created_at: time("2026-01-01 00:00:00").and_utc(),
            });
        }

        fn calculate(&self, today: &str) -> Result<Statement, String> {
            self.calculate_in(today, ClientTimeZone(chrono_tz::UTC))
        }

        fn calculate_in(
            &self,
            today: &str,
            time_zone: ClientTimeZone,
        ) -> Result<Statement, String> {
            calculate(
                &self.account,
                Some(&self.detail),
                &Ledger {
                    bills: &self.bills,
                    transfers: &self.transfers,
                    debts: &self.debts,
                    adjustments: &self.adjustments,
                    plans: &self.plans,
                    items: &self.items,
                },
                &self.dek,
                time_zone,
                date(today),
            )
        }
    }

    fn due(day: &str, ordinary: i64, installment: i64) -> DueAmount {
        DueAmount {
            due_date: date(day),
            billed_ordinary: ordinary,
            billed_installment: installment,
            billed_total: ordinary + installment,
            paid_ordinary: 0,
            paid_installment: 0,
            paid_total: 0,
            ordinary,
            installment,
            total: ordinary + installment,
        }
    }

    fn due_with_paid(
        day: &str,
        billed_ordinary: i64,
        paid_ordinary: i64,
        billed_installment: i64,
        paid_installment: i64,
    ) -> DueAmount {
        let ordinary = billed_ordinary - paid_ordinary;
        let installment = billed_installment - paid_installment;
        DueAmount {
            due_date: date(day),
            billed_ordinary,
            billed_installment,
            billed_total: billed_ordinary + billed_installment,
            paid_ordinary,
            paid_installment,
            paid_total: paid_ordinary + paid_installment,
            ordinary,
            installment,
            total: ordinary + installment,
        }
    }

    #[test]
    fn closing_day_is_billed_and_next_day_is_unbilled_until_its_close() {
        let mut f = Fixture::new(10, 28);
        f.bill(1, "2026-10-10 23:59:59", "expense", 60000);
        f.bill(2, "2026-10-11 00:00:00", "expense", 30000);
        let same_day = f.calculate("2026-10-10").unwrap();
        assert_eq!(same_day.due, vec![due("2026-10-28", 60000, 0)]);
        assert_eq!(same_day.unbilled, 0);
        assert!(same_day.has_future_entries);
        let statement = f.calculate("2026-10-11").unwrap();
        assert_eq!(statement.due, vec![due("2026-10-28", 60000, 0)]);
        assert_eq!(statement.unbilled, 30000);
        assert!(!statement.has_future_entries);
        let later = f.calculate("2026-11-10").unwrap();
        assert_eq!(later.unbilled, 0);
        assert_eq!(
            later.due,
            vec![due("2026-10-28", 60000, 0), due("2026-11-28", 30000, 0)]
        );
    }

    #[test]
    fn partial_repayments_pay_fifo_without_moving_overdue_dates() {
        let mut f = Fixture::new(1, 28);
        f.bill(1, "2026-08-02 00:00:00", "expense", 60000);
        f.bill(2, "2026-09-02 00:00:00", "expense", 40000);
        f.bill(3, "2026-10-02 00:00:00", "expense", 30000);
        f.transfer(1, "2026-10-10 00:00:00", true, 20000, 20000);
        let statement = f.calculate("2026-10-10").unwrap();
        assert_eq!(
            statement.due,
            vec![
                due_with_paid("2026-09-28", 60000, 20000, 0, 0),
                due("2026-10-28", 40000, 0),
            ]
        );
        assert_eq!(statement.unbilled, 30000);
        f.bill(4, "2026-10-11 00:00:00", "income", 45000);
        assert_eq!(
            f.calculate("2026-10-11").unwrap().due,
            vec![due_with_paid("2026-10-28", 40000, 5000, 0, 0)]
        );
    }

    #[test]
    fn prepayments_carry_and_actual_incoming_currency_amount_is_used() {
        let mut f = Fixture::new(10, 28);
        f.transfer(1, "2026-09-01 00:00:00", true, 10000, 70000);
        f.bill(1, "2026-09-02 00:00:00", "expense", 40000);
        f.bill(2, "2026-10-02 00:00:00", "expense", 50000);
        assert_eq!(
            f.calculate("2026-10-10").unwrap().due,
            vec![due_with_paid("2026-10-28", 50000, 30000, 0, 0)]
        );
        f.transfers[0].to_amount.clear();
        assert_eq!(
            f.calculate("2026-10-10").unwrap().due,
            vec![
                due_with_paid("2026-09-28", 40000, 10000, 0, 0),
                due("2026-10-28", 50000, 0),
            ]
        );
    }

    #[test]
    fn installment_payment_never_pays_ordinary_debt_twice() {
        let mut f = Fixture::new(1, 28);
        f.bill(1, "2026-09-02 00:00:00", "expense", 60000);
        f.bill(2, "2026-10-02 00:00:00", "expense", 30000);
        f.bill(3, "2026-10-02 00:00:00", "expense", 90000);
        f.plan(1, 3, "2026-10-28");
        f.item(1, 1, "2026-10-28", 30000, 900, 300);
        f.item(2, 1, "2026-11-28", 30000, 900, 300);
        f.item(3, 1, "2026-12-28", 30000, 900, 300);
        let statement = f.calculate("2026-10-10").unwrap();
        assert_eq!(statement.due, vec![due("2026-10-28", 60000, 31200)]);
        assert_eq!(statement.unbilled, 30000);
        assert_eq!(statement.installment_principal, 90000);
        assert_eq!(
            statement.next_installment,
            Some(due("2026-10-28", 0, 31200))
        );
        f.transfer(1, "2026-10-10 12:00:00", true, 30000, 30000);
        f.items[0].paid_at = Some(time("2026-10-10 12:00:00").and_utc());
        f.items[0].principal_transfer_id = Some(1);
        let paid = f.calculate("2026-10-10").unwrap();
        assert_eq!(
            paid.due,
            vec![due_with_paid("2026-10-28", 60000, 0, 31200, 31200)]
        );
        assert_eq!(paid.unbilled, 30000);
        assert_eq!(paid.installment_principal, 60000);
        assert_eq!(paid.next_installment, Some(due("2026-11-28", 0, 31200)));
        f.transfer(2, "2026-10-10 13:00:00", true, 20000, 20000);
        let partial = f.calculate("2026-10-10").unwrap();
        assert_eq!(
            partial.due,
            vec![due_with_paid("2026-10-28", 60000, 20000, 31200, 31200)]
        );
        assert_eq!(partial.unbilled, 30000);
    }

    #[test]
    fn installments_merge_dates_and_include_only_closed_periods() {
        let mut f = Fixture::new(20, 5);
        f.bill(1, "2026-09-01 00:00:00", "expense", 60000);
        f.plan(1, 1, "2026-10-05");
        f.item(1, 1, "2026-10-05", 20000, 100, 50);
        f.item(2, 1, "2026-11-05", 20000, 100, 50);
        f.item(3, 1, "2026-12-05", 20000, 100, 50);
        f.bill(2, "2026-09-02 00:00:00", "expense", 10000);
        f.plan(2, 2, "2026-10-05");
        f.item(4, 2, "2026-10-05", 10000, 200, 75);
        let before = f.calculate("2026-09-19").unwrap();
        assert!(before.due.is_empty());
        assert_eq!(before.unbilled_installment, 30425);
        assert_eq!(before.next_installment, Some(due("2026-10-05", 0, 30425)));
        let closed = f.calculate("2026-09-20").unwrap();
        assert_eq!(closed.unbilled_installment, 20150);
        assert_eq!(closed.due, vec![due("2026-10-05", 0, 30425)]);
        let overdue = f.calculate("2026-10-20").unwrap();
        assert_eq!(
            overdue.due,
            vec![due("2026-10-05", 0, 30425), due("2026-11-05", 0, 20150)]
        );
        assert_eq!(overdue.installment_principal, 70000);
    }

    #[test]
    fn future_installment_waits_for_its_billing_cycle() {
        let mut f = Fixture::new(20, 5);
        f.bill(1, "2026-09-01 00:00:00", "expense", 30000);
        f.plan(1, 1, "2027-02-05");
        f.item(1, 1, "2027-02-05", 30000, 0, 0);
        let statement = f.calculate("2026-11-25").unwrap();
        assert!(statement.due.is_empty());
        assert_eq!(statement.unbilled_installment, 0);
        assert_eq!(statement.installment_principal, 30000);
        assert_eq!(
            statement.next_installment,
            Some(due("2027-02-05", 0, 30000))
        );
    }

    #[test]
    fn timezone_and_scheduled_changes_determine_statement_month() {
        let mut f = Fixture::new(5, 12);
        f.detail.pending_billing_day = Some(20);
        f.detail.billing_day_effective_on = Some(date("2026-11-01"));
        f.bill(1, "2026-10-05 16:00:00", "expense", 10000);
        let utc = f.calculate("2026-10-06").unwrap();
        assert_eq!(utc.due, vec![due("2026-10-12", 10000, 0)]);
        let shanghai = ClientTimeZone(chrono_tz::Asia::Shanghai);
        let local = f.calculate_in("2026-10-06", shanghai).unwrap();
        assert_eq!(local.unbilled, 10000);
        assert!(local.due.is_empty());
        assert_eq!(
            f.calculate_in("2026-11-20", shanghai).unwrap().due,
            vec![due("2026-12-12", 10000, 0)]
        );
    }

    #[test]
    fn audit_offsets_are_reconstructed_then_replayed_not_double_counted() {
        let mut f = Fixture::new(10, 28);
        // 初始 -100 元，9 月增加欠款 50 元，10 月调高余额 80 元。
        f.account.balance_offset = crypto::encrypt_cents(&f.dek, -7000);
        f.adjustment(1, "2026-09-02 00:00:00", -10000, -15000);
        f.adjustment(2, "2026-10-02 00:00:00", -15000, -7000);
        let statement = f.calculate("2026-10-10").unwrap();
        assert!(statement.has_adjustments);
        assert_eq!(
            statement.due,
            vec![
                due_with_paid("2026-01-28", 10000, 8000, 0, 0),
                due("2026-09-28", 5000, 0),
            ]
        );
        assert!(!statement.has_future_entries);
    }

    #[test]
    fn future_entries_are_flagged_and_excluded_including_offset_and_plan() {
        let mut f = Fixture::new(10, 28);
        f.account.balance_offset = crypto::encrypt_cents(&f.dek, -15000);
        f.adjustment(1, "2026-11-01 00:00:00", -10000, -15000);
        f.bill(1, "2026-11-01 00:00:00", "expense", 30000);
        f.plan(1, 1, "2026-11-28");
        f.item(1, 1, "2026-11-28", 30000, 100, 50);
        f.transfer(1, "2026-11-02 00:00:00", true, 5000, 5000);
        f.debt(1, "2026-11-03 00:00:00", "lend", 7000);
        let statement = f.calculate("2026-10-10").unwrap();
        assert_eq!(statement.due, vec![due("2026-01-28", 10000, 0)]);
        assert_eq!(statement.installment_principal, 0);
        assert!(statement.next_installment.is_none());
        assert!(statement.has_adjustments && statement.has_future_entries);
        f.account.balance_offset = crypto::encrypt_cents(&f.dek, -5000);
        assert!(f.calculate("2026-10-10").unwrap().due.is_empty());
    }

    #[test]
    fn ordinary_outgoing_and_debt_directions_follow_existing_balance_rules() {
        let mut f = Fixture::new(10, 28);
        f.transfer(1, "2026-10-01 00:00:00", false, 10000, 9000);
        f.debt(1, "2026-10-02 00:00:00", "lend", 20000);
        f.debt(2, "2026-10-03 00:00:00", "repayment_paid", 30000);
        f.debt(3, "2026-10-04 00:00:00", "borrow", 5000);
        f.debt(4, "2026-10-05 00:00:00", "repayment_received", 8000);
        assert_eq!(
            f.calculate("2026-10-10").unwrap().due,
            vec![due_with_paid("2026-10-28", 60000, 13000, 0, 0)]
        );
    }

    #[test]
    fn same_timestamp_order_is_stable_by_source_and_id() {
        let mut f = Fixture::new(10, 28);
        f.bill(2, "2026-09-02 00:00:00", "expense", 20000);
        f.bill(1, "2026-09-02 00:00:00", "income", 10000);
        f.bill(3, "2026-10-02 00:00:00", "expense", 30000);
        f.transfer(1, "2026-10-03 00:00:00", true, 15000, 15000);
        let expected = f.calculate("2026-10-10").unwrap();
        f.bills.reverse();
        assert_eq!(f.calculate("2026-10-10").unwrap(), expected);
        assert_eq!(
            expected.due,
            vec![due_with_paid("2026-10-28", 30000, 5000, 0, 0)]
        );
    }

    #[test]
    fn installment_refund_cancels_schedule_without_repaying_unrelated_debt() {
        let mut f = Fixture::new(10, 28);
        f.bill(1, "2026-10-01 00:00:00", "expense", 30000);
        f.plan(1, 1, "2026-10-28");
        f.item(1, 1, "2026-10-28", 10000, 0, 100);
        f.item(2, 1, "2026-11-28", 10000, 0, 100);
        f.item(3, 1, "2026-12-28", 10000, 0, 100);
        f.bill(2, "2026-10-02 00:00:00", "expense", 10000);
        f.bill(3, "2026-10-03 00:00:00", "income", 5000);
        f.bills.last_mut().unwrap().refund_of_bill_id = Some(1);
        let paused = f.calculate("2026-10-10").unwrap();
        assert_eq!(paused.installment_principal, 25000);
        assert_eq!(paused.next_installment, None);
        assert_eq!(paused.due, vec![due("2026-10-28", 10000, 0)]);

        f.bills[2].amount = crypto::encrypt_cents(&f.dek, 30000);
        let refunded = f.calculate("2026-10-10").unwrap();
        assert_eq!(refunded.installment_principal, 0);
        assert_eq!(refunded.next_installment, None);
        assert_eq!(refunded.due, vec![due("2026-10-28", 10000, 0)]);

        // A real principal payment plus full cash refund leaves a genuine credit.
        f.transfer(1, "2026-10-02 12:00:00", true, 10000, 10000);
        f.items[0].paid_at = Some(time("2026-10-02 12:00:00").and_utc());
        f.items[0].principal_transfer_id = Some(1);
        let with_credit = f.calculate("2026-10-10").unwrap();
        assert!(with_credit.due.is_empty());
        assert_eq!(with_credit.installment_principal, 0);
    }

    #[test]
    fn deleted_returned_plan_rejoins_ordinary_debt_with_real_payments_and_refunds() {
        let mut f = Fixture::new(10, 28);
        f.bill(1, "2026-10-01 00:00:00", "expense", 30000);
        f.plan(1, 1, "2026-10-28");
        f.item(1, 1, "2026-10-28", 10000, 0, 100);
        f.item(2, 1, "2026-11-28", 10000, 0, 100);
        f.item(3, 1, "2026-12-28", 10000, 0, 100);
        f.transfer(1, "2026-10-02 12:00:00", true, 10000, 10000);
        f.items[0].paid_at = Some(time("2026-10-02 12:00:00").and_utc());
        f.items[0].principal_transfer_id = Some(1);
        f.bill(2, "2026-10-03 00:00:00", "expense", 7000);
        f.bill(3, "2026-10-04 00:00:00", "income", 5000);
        f.bills.last_mut().unwrap().refund_of_bill_id = Some(1);
        f.plans.get_mut(&1).unwrap().deleted_at = Some(time("2026-10-05 12:00:00").and_utc());

        let deleted = f.calculate("2026-10-10").unwrap();
        assert_eq!(
            deleted.due,
            vec![due_with_paid("2026-10-28", 32000, 10000, 0, 0)]
        );
        assert_eq!(deleted.installment_principal, 0);
        assert_eq!(deleted.next_installment, None);

        // Full refund after a real payment leaves genuine prepaid funds, not debt.
        f.bills[2].amount = crypto::encrypt_cents(&f.dek, 30000);
        let full = f.calculate("2026-10-10").unwrap();
        assert!(full.due.is_empty());
        assert_eq!(full.unbilled, 0);
        f.bill(4, "2026-10-06 00:00:00", "expense", 4000);
        assert_eq!(
            f.calculate("2026-10-10").unwrap().due,
            vec![due_with_paid("2026-10-28", 11000, 10000, 0, 0)]
        );
    }

    #[test]
    fn minimum_payment_conversion_reclassifies_debt_without_counting_payment_twice() {
        let mut f = Fixture::new(10, 28);
        f.bill(1, "2026-10-01 00:00:00", "expense", 100000);
        f.transfer(1, "2026-10-02 12:00:00", true, 10000, 10000);
        f.plan(1, 1, "2026-10-28");
        let plan = f.plans.get_mut(&1).unwrap();
        plan.bill_id = None;
        plan.principal = crypto::encrypt_cents(&f.dek, 90000);
        plan.converted_at = Some(time("2026-10-02 12:00:00"));
        plan.repayment_transfer_id = Some(1);
        f.item(1, 1, "2026-10-28", 30000, 0, 100);
        f.item(2, 1, "2026-11-28", 30000, 0, 100);
        f.item(3, 1, "2026-12-28", 30000, 0, 100);
        let converted = f.calculate("2026-10-10").unwrap();
        assert_eq!(converted.unbilled, 0);
        assert_eq!(
            converted.due,
            vec![due_with_paid("2026-10-28", 10000, 10000, 30100, 0)]
        );
        assert_eq!(converted.installment_principal, 90000);
        f.transfer(2, "2026-10-04 12:00:00", true, 30000, 30000);
        f.items[0].paid_at = Some(time("2026-10-04 12:00:00").and_utc());
        f.items[0].principal_transfer_id = Some(2);
        let paid = f.calculate("2026-10-10").unwrap();
        assert_eq!(paid.installment_principal, 60000);
        assert!(paid.due.is_empty());
        assert_eq!(
            paid.latest_settled_due,
            Some(due_with_paid("2026-10-28", 10000, 10000, 30100, 30100))
        );
        f.bill(2, "2026-10-05 00:00:00", "expense", 5000);
        assert_eq!(
            f.calculate("2026-10-10").unwrap().due,
            vec![due_with_paid("2026-10-28", 15000, 10000, 30100, 30100)]
        );
    }

    #[test]
    fn checked_cents_reject_debt_credit_adjustment_and_due_overflow() {
        let mut f = Fixture::new(10, 28);
        f.bill(1, "2026-10-01 00:00:00", "expense", i64::MIN);
        assert!(f.calculate("2026-10-10").is_err());
        f.bills.clear();
        f.bill(1, "2026-10-01 00:00:00", "expense", i64::MAX);
        f.bill(2, "2026-10-02 00:00:00", "expense", 1);
        assert!(f.calculate("2026-10-10").is_err());
        f.bills.clear();
        f.bill(1, "2026-10-01 00:00:00", "income", i64::MAX);
        f.bill(2, "2026-10-02 00:00:00", "income", 1);
        assert!(f.calculate("2026-10-10").is_err());
        f.bills.clear();
        f.adjustment(1, "2026-10-01 00:00:00", i64::MIN, i64::MAX);
        assert!(f.calculate("2026-10-10").is_err());
        f.adjustments.clear();
        f.bill(1, "2026-10-01 00:00:00", "expense", i64::MAX);
        f.bill(2, "2026-10-01 00:00:00", "expense", 1);
        f.plan(1, 2, "2026-10-28");
        f.item(1, 1, "2026-10-28", 1, 0, 0);
        assert!(f.calculate("2026-10-10").is_err());
    }

    #[test]
    fn ordinary_refund_before_close_cancels_original_bill_without_reducing_prior_statement() {
        let mut f = Fixture::new(10, 28);
        f.bill(1, "2026-10-05 12:00:00", "expense", 50000);
        f.bill(2, "2026-10-12 12:00:00", "expense", 30000);
        f.bill(3, "2026-10-14 12:00:00", "income", 30000);
        f.bills.last_mut().unwrap().refund_of_bill_id = Some(2);

        let statement = f.calculate("2026-10-15").unwrap();
        assert_eq!(statement.due, vec![due("2026-10-28", 50000, 0)]);
        assert_eq!(statement.unbilled_gross, 0);
        assert_eq!(statement.unbilled_paid, 0);
        assert_eq!(statement.unbilled, 0);

        // 出账后对 10 月账单部分退款，保留原应还 500 并记为已还/冲抵 200。
        f.bill(4, "2026-10-15 12:00:00", "income", 20000);
        f.bills.last_mut().unwrap().refund_of_bill_id = Some(1);
        let after = f.calculate("2026-10-15").unwrap();
        assert_eq!(
            after.due,
            vec![due_with_paid("2026-10-28", 50000, 20000, 0, 0)]
        );
    }

    #[test]
    fn refund_before_close_restores_prepayment_previously_applied_to_cancelled_bill() {
        let mut f = Fixture::new(10, 28);
        f.transfer(1, "2026-10-01 00:00:00", true, 20000, 20000);
        f.bill(1, "2026-10-05 12:00:00", "expense", 50000);
        f.bill(2, "2026-10-08 12:00:00", "income", 50000);
        f.bills.last_mut().unwrap().refund_of_bill_id = Some(1);

        let statement = f.calculate("2026-10-15").unwrap();
        assert!(statement.due.is_empty());
        assert_eq!(statement.latest_settled_due, None);
        assert_eq!(statement.prepayment, 20000);

        f.bill(3, "2026-10-12 12:00:00", "expense", 35000);
        let next = f.calculate("2026-10-15").unwrap();
        assert_eq!(next.unbilled_gross, 35000);
        assert_eq!(next.unbilled_paid, 20000);
        assert_eq!(next.unbilled, 15000);
        assert_eq!(next.prepayment, 0);
    }

    #[test]
    fn settled_current_statement_is_reported_until_due_date_passes() {
        let mut f = Fixture::new(10, 28);
        f.bill(1, "2026-10-05 12:00:00", "expense", 80000);
        f.bill(2, "2026-10-12 12:00:00", "expense", 20000);
        f.transfer(1, "2026-10-15 12:00:00", true, 80000, 80000);

        let within_grace = f.calculate("2026-10-20").unwrap();
        assert!(within_grace.due.is_empty());
        assert_eq!(
            within_grace.latest_settled_due,
            Some(due_with_paid("2026-10-28", 80000, 80000, 0, 0))
        );
        assert_eq!(within_grace.unbilled, 20000);

        let after_due = f.calculate("2026-10-29").unwrap();
        assert!(after_due.due.is_empty());
        assert_eq!(after_due.latest_settled_due, None);
        assert_eq!(after_due.unbilled, 20000);
    }

    #[test]
    fn reconciled_paid_installments_without_transfer_pair_with_ordinary_payments() {
        let mut f = Fixture::new(10, 28);
        f.bill(1, "2026-08-15 00:00:00", "expense", 98283);
        f.plan(1, 1, "2026-09-28");
        f.item(1, 1, "2026-09-28", 32761, 0, 0);
        f.item(2, 1, "2026-10-28", 32761, 0, 0);
        f.item(3, 1, "2026-11-28", 32761, 0, 0);
        f.items[0].paid_at = Some(time("2026-10-20 00:00:00").and_utc());
        f.items[1].paid_at = Some(time("2026-10-20 00:00:00").and_utc());
        // 历史普通还款（未关联 principal_transfer_id）还掉了前两期，再加一笔未出账普通消费。
        f.transfer(1, "2026-09-25 00:00:00", true, 32761, 32761);
        f.transfer(2, "2026-10-15 00:00:00", true, 32761, 32761);
        f.bill(2, "2026-10-16 00:00:00", "expense", 24015);

        let statement = f.calculate("2026-10-20").unwrap();
        assert!(statement.due.is_empty());
        assert_eq!(statement.prepayment, 0);
        assert_eq!(statement.unbilled, 24015);
        assert_eq!(statement.unbilled_installment, 32761);
        assert_eq!(statement.installment_principal, 32761);
        assert_eq!(
            statement.latest_settled_due,
            Some(due_with_paid("2026-10-28", 0, 0, 32761, 32761))
        );
    }

    #[test]
    fn edited_paid_installment_difference_reconciles_with_unbilled_debt() {
        let mut f = Fixture::new(10, 28);
        // 原分期 982.83，第 1 期还了 327.61，后修改第 1 期为 300.00（原账单同步为 955.22）。
        f.bill(1, "2026-09-01 00:00:00", "expense", 95522);
        f.plan(1, 1, "2026-09-28");
        f.item(1, 1, "2026-09-28", 30000, 0, 0);
        f.item(2, 1, "2026-10-28", 32761, 0, 0);
        f.item(3, 1, "2026-11-28", 32761, 0, 0);
        f.transfer(1, "2026-09-20 00:00:00", true, 32761, 32761);
        f.items[0].paid_at = Some(time("2026-09-20 00:00:00").and_utc());
        f.items[0].principal_transfer_id = Some(1);
        f.bill(2, "2026-10-12 00:00:00", "expense", 10000);

        let statement = f.calculate("2026-10-15").unwrap();
        // 多还的 27.61 冲抵未出账消费 100.00，剩余未出账 72.39。
        assert_eq!(statement.unbilled_gross, 10000);
        assert_eq!(statement.unbilled_paid, 2761);
        assert_eq!(statement.unbilled, 7239);
        assert_eq!(statement.installment_principal, 65522);
    }

    #[test]
    fn future_paid_installment_and_overpayment_outflow_stay_consistent() {
        let mut f = Fixture::new(10, 28);
        f.transfer(1, "2026-10-01 00:00:00", true, 50000, 50000);
        f.transfer(2, "2026-10-02 00:00:00", false, 30000, 30000);
        let statement = f.calculate("2026-10-15").unwrap();
        assert!(statement.due.is_empty());
        assert_eq!(statement.latest_settled_due, None);
        assert_eq!(statement.prepayment, 20000);

        f.bill(1, "2026-10-05 00:00:00", "expense", 60000);
        f.plan(1, 1, "2026-10-28");
        f.item(1, 1, "2026-10-28", 30000, 0, 0);
        f.item(2, 1, "2026-11-28", 30000, 0, 0);
        f.items[0].paid_at = Some(time("2026-10-20 00:00:00").and_utc());
        let before_future_paid = f.calculate("2026-10-15").unwrap();
        assert!(before_future_paid.has_future_entries);
        assert_eq!(before_future_paid.installment_principal, 60000);
        assert_eq!(before_future_paid.due, vec![due("2026-10-28", 0, 30000)]);
    }

    #[test]
    fn billing_cutoff_splits_closing_day_and_refund_timing_by_account_config() {
        // 存量信贷服务（空模式）自动按账单日当天计入下期（如花呗 1 日出账、9 日还）。
        let mut huabei = Fixture::new(1, 9);
        huabei.account.kind = "credit_service".into();
        huabei.bill(1, "2026-10-31 12:00:00", "expense", 40000);
        huabei.bill(2, "2026-11-01 08:00:00", "expense", 15000);
        let stmt = huabei.calculate("2026-11-01").unwrap();
        assert_eq!(stmt.due, vec![due("2026-11-09", 40000, 0)]);
        assert_eq!(stmt.unbilled, 15000);

        // 花呗 11月1日（账单日当天）对上期消费退款，属于出账后退款：保留原应还 400 并记为已还 100。
        huabei.bill(3, "2026-11-01 10:00:00", "income", 10000);
        huabei.bills.last_mut().unwrap().refund_of_bill_id = Some(1);
        let after_refund = huabei.calculate("2026-11-01").unwrap();
        assert_eq!(
            after_refund.due,
            vec![due_with_paid("2026-11-09", 40000, 10000, 0, 0)]
        );
        assert_eq!(after_refund.unbilled, 15000);

        // 信用卡按北京时间 17:00 割接（UTC 08:59 -> 北京 16:59 归本期；UTC 09:00 -> 北京 17:00 归下期）。
        let mut ccb = Fixture::new(15, 5);
        ccb.detail.billing_cutoff_mode = "cutoff_time".into();
        ccb.detail.billing_cutoff_time = "17:00".into();
        ccb.bill(1, "2026-11-15 08:59:00", "expense", 20000);
        ccb.bill(2, "2026-11-15 09:00:00", "expense", 35000);
        let shanghai = ClientTimeZone(chrono_tz::Asia::Shanghai);
        let ccb_stmt = ccb.calculate_in("2026-11-15", shanghai).unwrap();
        assert_eq!(ccb_stmt.due, vec![due("2026-12-05", 20000, 0)]);
        assert_eq!(ccb_stmt.unbilled, 35000);
    }

    #[test]
    fn ordinary_repayments_settle_billed_unpaid_installments_before_unbilled_debt() {
        // 复现花呗场景：10 日出账、20 日还，12 月账单包含普通消费 961.45 与未标已还分期 228.54，
        // 用户通过普通还款/分笔还款共还 1190.00，另产生 1 月未出账普通消费 709.57 与 1/2 月分期。
        let mut huabei = Fixture::new(10, 20);
        huabei.account.kind = "credit_service".into();
        huabei.bill(1, "2026-11-15 08:00:00", "expense", 96145);
        huabei.bill(2, "2026-11-12 08:00:00", "expense", 68561);
        huabei.plan(1, 2, "2026-12-20");
        huabei.item(1, 1, "2026-12-20", 22854, 0, 0);
        huabei.item(2, 1, "2027-01-20", 22854, 0, 0);
        huabei.item(3, 1, "2027-02-20", 22853, 0, 0);
        huabei.bill(3, "2026-12-12 08:00:00", "expense", 70957);
        // 分笔普通还款 1000.00 + 190.00 = 1190.00（均未绑定分期 principal_transfer_id）。
        huabei.transfer(1, "2026-12-11 08:00:00", true, 100000, 100000);
        huabei.transfer(2, "2026-12-13 08:00:00", true, 19000, 19000);

        let stmt = huabei.calculate("2026-12-15").unwrap();
        assert!(stmt.due.is_empty());
        assert_eq!(
            stmt.latest_settled_due,
            Some(due_with_paid("2026-12-20", 96145, 96145, 22854, 22854))
        );
        // 仅多还的 0.01 抵扣 1 月未出账普通消费，不再把 228.55 错算成未出账已还。
        assert_eq!(stmt.unbilled_gross, 70957);
        assert_eq!(stmt.unbilled_paid, 1);
        assert_eq!(stmt.unbilled, 70956);
        assert_eq!(stmt.unbilled_installment, 22854);
        assert_eq!(stmt.installment_principal, 45707);
        assert_eq!(stmt.next_installment, Some(due("2027-01-20", 0, 22854)));
        assert_eq!(stmt.unbilled + stmt.installment_principal, 116663);
        assert!(stmt.ordinary_settled_installment_items.contains(&1));
        assert!(stmt.ordinary_installment_remaining.is_empty());
    }
}
