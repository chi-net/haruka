use sea_orm::{
    ConnectionTrait, Database, DatabaseConnection, DbBackend, Schema, Statement, TransactionTrait,
};

use crate::entity::{
    aa_payment_method, aa_split, aa_split_participant, account, account_detail, balance_adjustment,
    bill, bill_share, budget, category, debt_person, debt_record, debt_request, exchange_rate,
    financial_plan, installment_item, installment_plan, investment_execution, investment_sms_event,
    market_closed_day, market_index_quote, meta, metro_map, passkey, preference,
    privacy_credential, recovery, recurring_investment, savings_project, sms_template,
    subscription, transfer,
};

pub async fn init() -> DatabaseConnection {
    let url =
        std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite://haruka.db?mode=rwc".to_string());
    let db = Database::connect(&url).await.expect("数据库连接失败");

    let builder = db.get_database_backend();
    let schema = Schema::new(DbBackend::Sqlite);
    let mut create_meta = schema.create_table_from_entity(meta::Entity);
    db.execute(builder.build(create_meta.if_not_exists()))
        .await
        .expect("建表失败");
    ensure_column(
        &db,
        "meta",
        "failed_password_rounds",
        "INTEGER NOT NULL DEFAULT 0",
    )
    .await;
    ensure_column(
        &db,
        "meta",
        "installment_reconcile_state",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "meta",
        "savings_target_state",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    let mut create_privacy = schema.create_table_from_entity(privacy_credential::Entity);
    db.execute(builder.build(create_privacy.if_not_exists()))
        .await
        .expect("创建隐私密码表失败");
    let mut create_recovery = schema.create_table_from_entity(recovery::Entity);
    db.execute(builder.build(create_recovery.if_not_exists()))
        .await
        .expect("建表失败");
    let mut create_passkeys = schema.create_table_from_entity(passkey::Entity);
    db.execute(builder.build(create_passkeys.if_not_exists()))
        .await
        .expect("建表失败");
    ensure_column(
        &db,
        "passkeys",
        "dek_wrappers",
        "TEXT NOT NULL DEFAULT '[]'",
    )
    .await;
    let mut create_preferences = schema.create_table_from_entity(preference::Entity);
    db.execute(builder.build(create_preferences.if_not_exists()))
        .await
        .expect("建表失败");
    ensure_column(&db, "preferences", "owner_name", "TEXT NOT NULL DEFAULT ''").await;
    ensure_column(
        &db,
        "preferences",
        "sms_api_token_hash",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "preferences",
        "footer_text",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(&db, "preferences", "icp_record", "TEXT NOT NULL DEFAULT ''").await;
    ensure_column(
        &db,
        "preferences",
        "public_security_record",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "preferences",
        "entry_time_lock_days",
        "INTEGER NOT NULL DEFAULT 14",
    )
    .await;
    db.execute(Statement::from_string(
        DbBackend::Sqlite,
        "INSERT OR IGNORE INTO preferences (id, default_currency, owner_name, sms_api_token_hash) VALUES (1, 'CNY', '', '')".to_string(),
    ))
    .await
    .expect("初始化默认货币失败");
    let mut create_exchange_rates = schema.create_table_from_entity(exchange_rate::Entity);
    db.execute(builder.build(create_exchange_rates.if_not_exists()))
        .await
        .expect("建表失败");
    let mut create_accounts = schema.create_table_from_entity(account::Entity);
    db.execute(builder.build(create_accounts.if_not_exists()))
        .await
        .expect("建表失败");
    ensure_column(&db, "accounts", "kind", "TEXT NOT NULL DEFAULT 'other'").await;
    ensure_column(&db, "accounts", "currency", "TEXT NOT NULL DEFAULT 'CNY'").await;
    ensure_column(
        &db,
        "accounts",
        "balance_offset",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "accounts",
        "parent_id",
        "INTEGER DEFAULT NULL REFERENCES accounts(id) ON DELETE CASCADE",
    )
    .await;
    ensure_column(&db, "accounts", "last_calibrated_at", "TEXT DEFAULT NULL").await;
    ensure_column(&db, "accounts", "sms_names", "TEXT NOT NULL DEFAULT ''").await;
    ensure_column(
        &db,
        "accounts",
        "transfer_fee_rate_bps",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "accounts",
        "is_transit_card",
        "BOOLEAN NOT NULL DEFAULT 0",
    )
    .await;
    let mut create_account_details = schema.create_table_from_entity(account_detail::Entity);
    db.execute(builder.build(create_account_details.if_not_exists()))
        .await
        .expect("建表失败");
    ensure_column(
        &db,
        "account_details",
        "credit_limit",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "account_details",
        "billing_day",
        "INTEGER NOT NULL DEFAULT 0",
    )
    .await;
    ensure_column(
        &db,
        "account_details",
        "pending_billing_day",
        "INTEGER DEFAULT NULL",
    )
    .await;
    ensure_column(
        &db,
        "account_details",
        "billing_day_effective_on",
        "DATE DEFAULT NULL",
    )
    .await;
    ensure_column(
        &db,
        "account_details",
        "repayment_day",
        "INTEGER NOT NULL DEFAULT 0",
    )
    .await;
    ensure_column(
        &db,
        "account_details",
        "billing_cutoff_mode",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "account_details",
        "billing_cutoff_time",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    let mut create_balance_adjustments =
        schema.create_table_from_entity(balance_adjustment::Entity);
    db.execute(builder.build(create_balance_adjustments.if_not_exists()))
        .await
        .expect("建表失败");
    ensure_column(&db, "balance_adjustments", "installment_item_id", "INTEGER").await;
    let mut create_bills = schema.create_table_from_entity(bill::Entity);
    db.execute(builder.build(create_bills.if_not_exists()))
        .await
        .expect("建表失败");
    ensure_column(&db, "bills", "is_food", "BOOLEAN NOT NULL DEFAULT 0").await;
    ensure_column(&db, "bills", "category_id", "INTEGER DEFAULT NULL").await;
    ensure_column(&db, "bills", "is_private", "BOOLEAN NOT NULL DEFAULT 0").await;
    ensure_column(&db, "bills", "refund_of_bill_id", "INTEGER DEFAULT NULL").await;
    ensure_column(&db, "bills", "is_aa", "BOOLEAN NOT NULL DEFAULT 0").await;
    ensure_column(&db, "bills", "aa_of_bill_id", "INTEGER DEFAULT NULL").await;
    db.execute(Statement::from_string(
        DbBackend::Sqlite,
        "CREATE INDEX IF NOT EXISTS idx_bills_refund_of ON bills (refund_of_bill_id)".to_string(),
    ))
    .await
    .expect("创建退款来源索引失败");
    db.execute(Statement::from_string(
        DbBackend::Sqlite,
        "CREATE INDEX IF NOT EXISTS idx_bills_aa_of ON bills (aa_of_bill_id)".to_string(),
    ))
    .await
    .expect("创建 AA 关联索引失败");
    let mut create_bill_shares = schema.create_table_from_entity(bill_share::Entity);
    db.execute(builder.build(create_bill_shares.if_not_exists()))
        .await
        .expect("建表失败");
    let mut create_budgets = schema.create_table_from_entity(budget::Entity);
    db.execute(builder.build(create_budgets.if_not_exists()))
        .await
        .expect("建预算表失败");
    let mut create_installment_plans = schema.create_table_from_entity(installment_plan::Entity);
    db.execute(builder.build(create_installment_plans.if_not_exists()))
        .await
        .expect("建表失败");
    let mut create_installment_items = schema.create_table_from_entity(installment_item::Entity);
    db.execute(builder.build(create_installment_items.if_not_exists()))
        .await
        .expect("建表失败");
    ensure_column(&db, "installment_items", "repayment_account_id", "INTEGER").await;
    ensure_column(&db, "installment_items", "principal_transfer_id", "INTEGER").await;
    ensure_column(&db, "installment_items", "charge_bill_id", "INTEGER").await;
    ensure_column(
        &db,
        "installment_items",
        "bill_adjusted",
        "BOOLEAN NOT NULL DEFAULT 0",
    )
    .await;
    ensure_column(
        &db,
        "installment_plans",
        "principal",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "installment_plans",
        "repayment_transfer_id",
        "INTEGER DEFAULT NULL",
    )
    .await;
    ensure_column(
        &db,
        "installment_plans",
        "converted_at",
        "TEXT DEFAULT NULL",
    )
    .await;
    ensure_column(
        &db,
        "installment_plans",
        "refund_reviewed_amount",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(&db, "installment_plans", "deleted_at", "TEXT DEFAULT NULL").await;
    upgrade_nullable_installment_bill(&db).await;
    let mut create_transfers = schema.create_table_from_entity(transfer::Entity);
    db.execute(builder.build(create_transfers.if_not_exists()))
        .await
        .expect("建表失败");
    ensure_column(&db, "transfers", "to_amount", "TEXT NOT NULL DEFAULT ''").await;
    ensure_column(&db, "transfers", "fee_rate_bps", "TEXT NOT NULL DEFAULT ''").await;
    ensure_column(&db, "transfers", "fee_amount", "TEXT NOT NULL DEFAULT ''").await;
    ensure_column(&db, "transfers", "fee_bill_id", "INTEGER DEFAULT NULL").await;
    ensure_column(&db, "transfers", "kind", "TEXT NOT NULL DEFAULT 'transfer'").await;
    let mut create_recurring_investments =
        schema.create_table_from_entity(recurring_investment::Entity);
    db.execute(builder.build(create_recurring_investments.if_not_exists()))
        .await
        .expect("建表失败");
    ensure_column(
        &db,
        "recurring_investments",
        "fee_rate_bps",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "recurring_investments",
        "strategy",
        "TEXT NOT NULL DEFAULT 'fixed'",
    )
    .await;
    ensure_column(
        &db,
        "recurring_investments",
        "index_code",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "recurring_investments",
        "moving_average_days",
        "INTEGER NOT NULL DEFAULT 180",
    )
    .await;
    let mut create_investment_executions =
        schema.create_table_from_entity(investment_execution::Entity);
    db.execute(builder.build(create_investment_executions.if_not_exists()))
        .await
        .expect("建表失败");
    ensure_column(&db, "investment_executions", "fee_bill_id", "INTEGER").await;
    ensure_column(
        &db,
        "investment_executions",
        "base_amount",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "investment_executions",
        "multiplier_bps",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "investment_executions",
        "strategy",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "investment_executions",
        "index_code",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "investment_executions",
        "moving_average_days",
        "INTEGER NOT NULL DEFAULT 0",
    )
    .await;
    ensure_column(&db, "investment_executions", "quote_date", "DATE").await;
    ensure_column(
        &db,
        "investment_executions",
        "index_close",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "investment_executions",
        "moving_average",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    db.execute(Statement::from_string(
        DbBackend::Sqlite,
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_investment_execution_plan_date ON investment_executions (plan_id, trade_date)".to_string(),
    ))
    .await
    .expect("创建定投执行唯一索引失败");
    let mut create_investment_sms_events =
        schema.create_table_from_entity(investment_sms_event::Entity);
    db.execute(builder.build(create_investment_sms_events.if_not_exists()))
        .await
        .expect("建定投短信事件表失败");
    ensure_column(&db, "investment_sms_events", "transfer_id", "INTEGER").await;
    ensure_column(&db, "investment_sms_events", "bill_id", "INTEGER").await;
    ensure_column(
        &db,
        "investment_sms_events",
        "sender",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "investment_sms_events",
        "parsed",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    let mut create_sms_templates = schema.create_table_from_entity(sms_template::Entity);
    db.execute(builder.build(create_sms_templates.if_not_exists()))
        .await
        .expect("建短信模板表失败");
    let mut create_financial_plans = schema.create_table_from_entity(financial_plan::Entity);
    db.execute(builder.build(create_financial_plans.if_not_exists()))
        .await
        .expect("建理财配置表失败");
    db.execute(Statement::from_string(
        DbBackend::Sqlite,
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_investment_sms_event_hash ON investment_sms_events (event_hash)".to_string(),
    ))
    .await
    .expect("创建定投短信去重索引失败");
    let mut create_market_closed_days = schema.create_table_from_entity(market_closed_day::Entity);
    db.execute(builder.build(create_market_closed_days.if_not_exists()))
        .await
        .expect("建表失败");
    seed_market_closed_days(&db).await;
    let mut create_market_index_quotes =
        schema.create_table_from_entity(market_index_quote::Entity);
    db.execute(builder.build(create_market_index_quotes.if_not_exists()))
        .await
        .expect("建指数行情缓存表失败");
    let mut create_debt_people = schema.create_table_from_entity(debt_person::Entity);
    db.execute(builder.build(create_debt_people.if_not_exists()))
        .await
        .expect("建表失败");
    let mut create_debt_records = schema.create_table_from_entity(debt_record::Entity);
    db.execute(builder.build(create_debt_records.if_not_exists()))
        .await
        .expect("建表失败");
    let mut create_debt_requests = schema.create_table_from_entity(debt_request::Entity);
    db.execute(builder.build(create_debt_requests.if_not_exists()))
        .await
        .expect("建借还请求表失败");
    for mut entity in [
        schema.create_table_from_entity(crate::entity::linked_instance::Entity),
        schema.create_table_from_entity(crate::entity::federated_request::Entity),
        schema.create_table_from_entity(crate::entity::federated_event::Entity),
    ] {
        db.execute(builder.build(entity.if_not_exists()))
            .await
            .expect("建联邦配对与请求表失败");
    }
    ensure_column(&db, "linked_instances", "person_id", "INTEGER").await;
    ensure_column(
        &db,
        "debt_requests",
        "requires_confirmation",
        "BOOLEAN NOT NULL DEFAULT 1",
    )
    .await;
    ensure_column(&db, "debt_requests", "origin_debt_record_id", "INTEGER").await;
    ensure_column(
        &db,
        "debt_requests",
        "proof_version",
        "INTEGER NOT NULL DEFAULT 1",
    )
    .await;
    ensure_column(
        &db,
        "debt_requests",
        "verification_digest",
        "BLOB NOT NULL DEFAULT X''",
    )
    .await;
    ensure_column(
        &db,
        "debt_requests",
        "repayment_digest",
        "BLOB NOT NULL DEFAULT X''",
    )
    .await;
    ensure_column(
        &db,
        "debt_requests",
        "repayment_submission",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "debt_requests",
        "interest_amount",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(&db, "debt_requests", "repayment_submitted_at", "TIMESTAMP").await;
    ensure_column(&db, "debt_requests", "verified_at", "TIMESTAMP").await;
    ensure_column(&db, "debt_requests", "repayment_debt_record_id", "INTEGER").await;
    ensure_column(&db, "debt_requests", "repayment_account_id", "INTEGER").await;
    ensure_column(
        &db,
        "debt_requests",
        "settled_amount",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(&db, "debt_requests", "settled_at", "TIMESTAMP").await;
    ensure_column(
        &db,
        "debt_requests",
        "settlement",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "debt_requests",
        "settlement_digest",
        "BLOB NOT NULL DEFAULT X''",
    )
    .await;
    db.execute(Statement::from_string(
        DbBackend::Sqlite,
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_debt_request_settled_origin ON debt_requests (confirmed_debt_record_id) WHERE settled_at IS NOT NULL".to_string(),
    ))
    .await
    .expect("创建借款结清索引失败");
    db.execute(Statement::from_string(
        DbBackend::Sqlite,
        "UPDATE debt_requests SET status = 'confirmed', verification_digest = X'', verified_at = NULL WHERE status = 'verified'".to_string(),
    ))
    .await
    .expect("修正旧借还最终确认状态失败");
    let mut create_categories = schema.create_table_from_entity(category::Entity);
    db.execute(builder.build(create_categories.if_not_exists()))
        .await
        .expect("建表失败");
    ensure_column(&db, "categories", "is_food", "BOOLEAN NOT NULL DEFAULT 0").await;
    ensure_column(&db, "categories", "count_limit", "TEXT NOT NULL DEFAULT ''").await;
    ensure_column(
        &db,
        "categories",
        "count_limit_period",
        "TEXT NOT NULL DEFAULT 'month'",
    )
    .await;
    let mut create_savings_projects = schema.create_table_from_entity(savings_project::Entity);
    db.execute(builder.build(create_savings_projects.if_not_exists()))
        .await
        .expect("建攒钱项目表失败");
    ensure_column(
        &db,
        "savings_projects",
        "kind",
        "TEXT NOT NULL DEFAULT 'item'",
    )
    .await;
    ensure_column(
        &db,
        "savings_projects",
        "target_amount",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(
        &db,
        "savings_projects",
        "saved_amount",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(&db, "savings_projects", "end_at", "TIMESTAMP").await;

    ensure_column(
        &db,
        "savings_projects",
        "status",
        "TEXT NOT NULL DEFAULT 'active'",
    )
    .await;
    ensure_column(
        &db,
        "savings_projects",
        "realized_amount",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    ensure_column(&db, "savings_projects", "realized_at", "TIMESTAMP").await;
    ensure_column(
        &db,
        "savings_projects",
        "realized_note",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;

    rebuild_savings_projects_without_unique(&db).await;

    let mut create_subscriptions = schema.create_table_from_entity(subscription::Entity);
    db.execute(builder.build(create_subscriptions.if_not_exists()))
        .await
        .expect("建表失败");
    ensure_column(
        &db,
        "subscriptions",
        "period",
        "TEXT NOT NULL DEFAULT 'month'",
    )
    .await;
    ensure_column(
        &db,
        "subscriptions",
        "currency",
        "TEXT NOT NULL DEFAULT 'CNY'",
    )
    .await;
    ensure_column(&db, "subscriptions", "auto_debit_account_id", "INTEGER").await;
    ensure_column(
        &db,
        "subscriptions",
        "balance_check_days",
        "INTEGER NOT NULL DEFAULT 3",
    )
    .await;
    ensure_column(&db, "subscriptions", "paused", "BOOLEAN NOT NULL DEFAULT 0").await;
    ensure_column(
        &db,
        "bill_shares",
        "source_bill_ids",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;

    let mut create_aa_payment_methods = schema.create_table_from_entity(aa_payment_method::Entity);
    db.execute(builder.build(create_aa_payment_methods.if_not_exists()))
        .await
        .expect("创建 AA 收款方式表失败");
    let mut create_metro_maps = schema.create_table_from_entity(metro_map::Entity);
    db.execute(builder.build(create_metro_maps.if_not_exists()))
        .await
        .expect("创建地铁图缓存表失败");
    let mut create_aa_splits = schema.create_table_from_entity(aa_split::Entity);
    db.execute(builder.build(create_aa_splits.if_not_exists()))
        .await
        .expect("创建 AA 结算单表失败");
    ensure_column(
        &db,
        "aa_splits",
        "source_bill_ids",
        "TEXT NOT NULL DEFAULT ''",
    )
    .await;
    db.execute(Statement::from_string(
        DbBackend::Sqlite,
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_aa_splits_token_hash ON aa_splits (token_hash) WHERE token_hash IS NOT NULL".to_string(),
    ))
    .await
    .expect("创建 AA 公开令牌索引失败");
    let mut create_aa_split_participants =
        schema.create_table_from_entity(aa_split_participant::Entity);
    db.execute(builder.build(create_aa_split_participants.if_not_exists()))
        .await
        .expect("创建 AA 参与人表失败");
    db.execute(Statement::from_string(
        DbBackend::Sqlite,
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_aa_split_participants_key ON aa_split_participants (split_id, participant_key)".to_string(),
    ))
    .await
    .expect("创建 AA 参与人唯一索引失败");

    db
}

/// SQLite cannot drop NOT NULL in place. Keep both related tables on the same
/// transaction connection, removing children before their parent to avoid cascades.
async fn upgrade_nullable_installment_bill(db: &DatabaseConnection) {
    let rows = db
        .query_all(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA table_info(installment_plans)".to_string(),
        ))
        .await
        .expect("读取分期表结构失败");
    if !rows.iter().any(|row| {
        row.try_get::<String>("", "name")
            .is_ok_and(|name| name == "bill_id")
            && row
                .try_get::<i64>("", "notnull")
                .is_ok_and(|value| value != 0)
    }) {
        return;
    }
    let tx = db.begin().await.expect("开始升级分期表失败");
    let suffix = format!("{:032x}", rand::random::<u128>());
    let plans_backup = format!("installment_plans_backup_{suffix}");
    let items_backup = format!("installment_items_backup_{suffix}");
    const PLANS: &str = "id, bill_id, account_id, principal, repayment_transfer_id, converted_at, refund_reviewed_amount, term_months, method, annual_rate_bps, fee, first_due_date, deleted_at, created_at";
    const ITEMS: &str = "id, plan_id, sequence, due_date, principal, interest, fee, total, paid_at, repayment_account_id, principal_transfer_id, charge_bill_id, created_at";
    for sql in [
        format!("CREATE TEMP TABLE {plans_backup} AS SELECT {PLANS} FROM installment_plans"),
        format!("CREATE TEMP TABLE {items_backup} AS SELECT {ITEMS} FROM installment_items"),
        "DROP TABLE installment_items".into(),
        "DROP TABLE installment_plans".into(),
    ] {
        tx.execute(Statement::from_string(DbBackend::Sqlite, sql))
            .await
            .expect("备份分期表失败");
    }
    let schema = Schema::new(DbBackend::Sqlite);
    let builder = tx.get_database_backend();
    tx.execute(builder.build(&schema.create_table_from_entity(installment_plan::Entity)))
        .await
        .expect("重建分期计划表失败");
    tx.execute(builder.build(&schema.create_table_from_entity(installment_item::Entity)))
        .await
        .expect("重建分期明细表失败");
    for sql in [
        format!("INSERT INTO installment_plans ({PLANS}) SELECT {PLANS} FROM {plans_backup}"),
        format!("INSERT INTO installment_items ({ITEMS}) SELECT {ITEMS} FROM {items_backup}"),
        format!("DROP TABLE {items_backup}"),
        format!("DROP TABLE {plans_backup}"),
    ] {
        tx.execute(Statement::from_string(DbBackend::Sqlite, sql))
            .await
            .expect("恢复分期数据失败");
    }
    tx.commit().await.expect("提交分期表升级失败");
}

async fn seed_market_closed_days(db: &DatabaseConnection) {
    // 上海证券交易所公布的 2025、2026 年休市安排。周末也列入部分公告范围，
    // 但交易日判断本身会先排除周六和周日。
    const CLOSED_DAYS: &[(&str, &str)] = &[
        ("2025-01-01", "元旦"),
        ("2025-01-28", "春节"),
        ("2025-01-29", "春节"),
        ("2025-01-30", "春节"),
        ("2025-01-31", "春节"),
        ("2025-02-03", "春节"),
        ("2025-02-04", "春节"),
        ("2025-04-04", "清明节"),
        ("2025-05-01", "劳动节"),
        ("2025-05-02", "劳动节"),
        ("2025-05-05", "劳动节"),
        ("2025-06-02", "端午节"),
        ("2025-10-01", "国庆节、中秋节"),
        ("2025-10-02", "国庆节、中秋节"),
        ("2025-10-03", "国庆节、中秋节"),
        ("2025-10-06", "国庆节、中秋节"),
        ("2025-10-07", "国庆节、中秋节"),
        ("2025-10-08", "国庆节、中秋节"),
        ("2026-01-01", "元旦"),
        ("2026-01-02", "元旦"),
        ("2026-02-16", "春节"),
        ("2026-02-17", "春节"),
        ("2026-02-18", "春节"),
        ("2026-02-19", "春节"),
        ("2026-02-20", "春节"),
        ("2026-02-23", "春节"),
        ("2026-04-06", "清明节"),
        ("2026-05-01", "劳动节"),
        ("2026-05-04", "劳动节"),
        ("2026-05-05", "劳动节"),
        ("2026-06-19", "端午节"),
        ("2026-09-25", "中秋节"),
        ("2026-10-01", "国庆节"),
        ("2026-10-02", "国庆节"),
        ("2026-10-05", "国庆节"),
        ("2026-10-06", "国庆节"),
        ("2026-10-07", "国庆节"),
    ];
    for (date, name) in CLOSED_DAYS {
        db.execute(Statement::from_string(
            DbBackend::Sqlite,
            format!(
                "INSERT OR IGNORE INTO market_closed_days (date, name, source, created_at) VALUES ('{date}', '{name}', 'builtin', CURRENT_TIMESTAMP)"
            ),
        ))
        .await
        .expect("初始化中国大陆市场休市日失败");
    }
}

async fn ensure_column(
    db: &DatabaseConnection,
    table: &'static str,
    column: &'static str,
    definition: &'static str,
) {
    let rows = db
        .query_all(Statement::from_string(
            DbBackend::Sqlite,
            format!("PRAGMA table_info({table})"),
        ))
        .await
        .expect("读取表结构失败");
    let exists = rows.iter().any(|row| {
        row.try_get::<String>("", "name")
            .is_ok_and(|name| name == column)
    });
    if !exists {
        db.execute(Statement::from_string(
            DbBackend::Sqlite,
            format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
        ))
        .await
        .unwrap_or_else(|error| panic!("升级 {table}.{column} 失败: {error}"));
    }
}

async fn rebuild_savings_projects_without_unique(db: &DatabaseConnection) {
    let indexes = db
        .query_all(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA index_list('savings_projects')".to_string(),
        ))
        .await
        .expect("读取攒钱表索引失败");
    let mut has_unique_account = false;
    for index in indexes {
        let unique: i64 = index.try_get("", "unique").unwrap_or(0);
        if unique == 0 {
            continue;
        }
        let name: String = index.try_get("", "name").unwrap_or_default();
        let columns = db
            .query_all(Statement::from_string(
                DbBackend::Sqlite,
                format!("PRAGMA index_info('{}')", name.replace('\'', "''")),
            ))
            .await
            .expect("读取攒钱表索引列失败");
        if columns.iter().any(|column| {
            column
                .try_get::<String>("", "name")
                .is_ok_and(|value| value == "account_id")
        }) {
            has_unique_account = true;
            break;
        }
    }
    if !has_unique_account {
        return;
    }
    let transaction = db.begin().await.expect("开始重建攒钱表失败");
    let statements = [
        "ALTER TABLE savings_projects RENAME TO savings_projects_unique_legacy",
        "CREATE TABLE savings_projects (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            kind TEXT NOT NULL DEFAULT 'item',
            target_amount TEXT NOT NULL DEFAULT '',
            account_id INTEGER NOT NULL,
            saved_amount TEXT NOT NULL DEFAULT '',
            source_account_id INTEGER,
            amount TEXT NOT NULL,
            cycle TEXT NOT NULL,
            next_run_at DATETIME,
            auto_enabled BOOLEAN NOT NULL DEFAULT 0,
            status TEXT NOT NULL DEFAULT 'active',
            realized_amount TEXT NOT NULL DEFAULT '',
            realized_at DATETIME,
            realized_note TEXT NOT NULL DEFAULT '',
            end_at DATETIME,
            note TEXT NOT NULL,
            created_at DATETIME NOT NULL
        )",
        "INSERT INTO savings_projects (
            id, name, kind, target_amount, account_id, saved_amount,
            source_account_id, amount, cycle, next_run_at, auto_enabled,
            status, realized_amount, realized_at, realized_note, end_at,
            note, created_at
        ) SELECT
            id, name, kind, target_amount, account_id, saved_amount,
            source_account_id, amount, cycle, next_run_at, auto_enabled,
            status, realized_amount, realized_at, realized_note, end_at,
            note, created_at
        FROM savings_projects_unique_legacy",
        "DROP TABLE savings_projects_unique_legacy",
    ];
    for sql in statements {
        transaction
            .execute(Statement::from_string(DbBackend::Sqlite, sql.to_string()))
            .await
            .expect("重建攒钱表失败");
    }
    transaction.commit().await.expect("提交攒钱表重建失败");
}
