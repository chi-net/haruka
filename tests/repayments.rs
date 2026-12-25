use reqwest::{header, Client, Response, StatusCode};
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};
use serde_json::Value;
use std::{
    net::TcpListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);
struct TestApp {
    child: Child,
    directory: PathBuf,
    db: DatabaseConnection,
    client: Client,
    url: String,
    cookie: String,
}
impl TestApp {
    async fn start() -> Self {
        let app = Self::start_with_default_lock().await;
        assert_eq!(
            app.post(
                "/settings/time-lock",
                &[("entry_time_lock_days", "0".into())]
            )
            .await
            .status(),
            StatusCode::SEE_OTHER
        );
        app
    }
    async fn start_with_default_lock() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "haruka-repayments-{}-{nonce}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let database_url = format!(
            "sqlite://{}?mode=rwc",
            directory.join("haruka.db").display()
        );
        let child = Command::new(env!("CARGO_BIN_EXE_haruka"))
            .args(["--listen", &address.to_string()])
            .env("DATABASE_URL", &database_url)
            .env_remove("PASSKEY_ORIGIN")
            .env_remove("PASSKEY_RP_ID")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap();
        let url = format!("http://{address}");
        let deadline = Instant::now() + Duration::from_secs(20);
        while client.get(format!("{url}/setup")).send().await.is_err() {
            assert!(Instant::now() < deadline, "server startup failed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let response = client
            .post(format!("{url}/setup"))
            .form(&[
                ("password", "repayment-regression-only"),
                ("confirm", "repayment-regression-only"),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let app = Self {
            child,
            directory,
            db: Database::connect(&database_url).await.unwrap(),
            client,
            url,
            cookie,
        };
        assert_eq!(
            app.post(
                "/categories",
                &[("kind", "expense".into()), ("name", "还款回归消费".into())]
            )
            .await
            .status(),
            StatusCode::SEE_OTHER
        );
        app
    }
    async fn post(&self, path: &str, fields: &[(&str, String)]) -> Response {
        self.client
            .post(format!("{}{path}", self.url))
            .header(header::COOKIE, &self.cookie)
            .header(header::ACCEPT, "application/json")
            .form(fields)
            .send()
            .await
            .unwrap()
    }
    async fn get(&self, path: &str) -> Response {
        self.client
            .get(format!("{}{path}", self.url))
            .header(header::COOKIE, &self.cookie)
            .send()
            .await
            .unwrap()
    }
    async fn scalar(&self, sql: &str) -> i64 {
        self.db
            .query_one(Statement::from_string(DbBackend::Sqlite, sql.to_owned()))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "value")
            .unwrap()
    }
    async fn text(&self, sql: &str) -> String {
        self.db
            .query_one(Statement::from_string(DbBackend::Sqlite, sql.to_owned()))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "value")
            .unwrap()
    }
    async fn account(&self, kind: &str, currency: &str) -> i64 {
        self.account_with_billing(kind, currency, 1).await
    }
    async fn account_with_billing(&self, kind: &str, currency: &str, billing_day: i32) -> i64 {
        assert_eq!(
            self.post(
                "/accounts",
                &[
                    ("name", "还款回归账户".into()),
                    ("account_kind", kind.into()),
                    ("currency", currency.into()),
                    ("card_number", String::new()),
                    ("account_username", String::new()),
                    ("credit_limit", "10000".into()),
                    ("billing_day", billing_day.to_string()),
                    ("repayment_day", "20".into()),
                    ("note", String::new()),
                    ("transfer_fee_rate", "2".into()),
                ]
            )
            .await
            .status(),
            StatusCode::SEE_OTHER
        );
        self.scalar("SELECT MAX(id) AS value FROM accounts").await
    }
    async fn asset_account(&self, currency: &str) -> i64 {
        assert_eq!(
            self.post(
                "/accounts",
                &[
                    ("name", "攒钱回归账户".into()),
                    ("account_kind", "bank".into()),
                    ("currency", currency.into()),
                    ("card_number", "6222000000001234".into()),
                    ("account_username", String::new()),
                    ("credit_limit", "0".into()),
                    ("billing_day", "1".into()),
                    ("repayment_day", "20".into()),
                    ("note", String::new()),
                    ("transfer_fee_rate", "0".into()),
                ]
            )
            .await
            .status(),
            StatusCode::SEE_OTHER
        );
        self.scalar("SELECT MAX(id) AS value FROM accounts").await
    }

    async fn force_balance(&self, account: i64, balance: &str) {
        assert_eq!(
            self.post(
                &format!("/accounts/{account}/balance"),
                &[("balance", balance.into())]
            )
            .await
            .status(),
            StatusCode::SEE_OTHER
        );
    }
    async fn balance(&self, account: i64) -> String {
        let response = self
            .get(&format!("/accounts/{account}/balance-summary"))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        response.json::<Value>().await.unwrap()["balance"]
            .as_str()
            .unwrap()
            .into()
    }
    async fn bill(&self, account: i64, amount: &str) -> i64 {
        let response = self
            .post(
                "/bills",
                &[
                    ("account_id", account.to_string()),
                    ("kind", "expense".into()),
                    ("amount", amount.into()),
                    ("category", "还款回归消费".into()),
                    ("note", "原消费不能修改".into()),
                    (
                        "happened_at",
                        (chrono::Utc::now() - chrono::Duration::days(1))
                            .format("%Y-%m-%dT%H:%M")
                            .to_string(),
                    ),
                ],
            )
            .await;
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        self.scalar("SELECT MAX(id) AS value FROM bills").await
    }
    async fn installment_bill(
        &self,
        account: i64,
        amount: &str,
        first_due: chrono::NaiveDate,
    ) -> i64 {
        assert_eq!(
            self.post(
                "/bills",
                &[
                    ("account_id", account.to_string()),
                    ("kind", "expense".into()),
                    ("amount", amount.into()),
                    ("category", "还款回归消费".into()),
                    ("note", "分期账单".into()),
                    (
                        "happened_at",
                        (chrono::Utc::now() - chrono::Duration::days(90))
                            .format("%Y-%m-%dT%H:%M")
                            .to_string()
                    ),
                    ("use_installment", "true".into()),
                    ("installment_term", "3".into()),
                    ("installment_method", "equal_principal".into()),
                    ("installment_annual_rate", "0".into()),
                    ("installment_fee", "0".into()),
                    ("installment_first_due_date", first_due.to_string()),
                ]
            )
            .await
            .status(),
            StatusCode::OK
        );
        self.scalar("SELECT MAX(id) AS value FROM bills").await
    }
    fn fields(from: i64, to: i64, mode: &str, amount: &str) -> Vec<(&'static str, String)> {
        vec![
            ("mode", mode.into()),
            ("from_account_id", from.to_string()),
            ("to_account_id", to.to_string()),
            ("amount", amount.into()),
            ("note", "真实还款".into()),
            (
                "happened_at",
                chrono::Utc::now().format("%Y-%m-%dT%H:%M").to_string(),
            ),
        ]
    }
    fn minimum(from: i64, to: i64, amount: &str, ordinary: &str) -> Vec<(&'static str, String)> {
        let mut fields = Self::fields(from, to, "minimum", amount);
        fields.extend([
            ("ordinary_cents", ordinary.into()),
            ("installment_term", "3".into()),
            ("installment_method", "equal_principal".into()),
            ("installment_annual_rate", "0".into()),
            ("installment_fee", "3".into()),
            (
                "installment_first_due_date",
                (chrono::Utc::now().date_naive() + chrono::Months::new(1)).to_string(),
            ),
        ]);
        fields
    }
    async fn options(&self, account: i64) -> Value {
        let response = self
            .get(&format!("/repayments/options?account_id={account}"))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers()[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("no-store"));
        response.json().await.unwrap()
    }
    async fn counts(&self) -> (i64, i64, i64) {
        (
            self.scalar("SELECT COUNT(*) AS value FROM transfers").await,
            self.scalar("SELECT COUNT(*) AS value FROM bills").await,
            self.scalar("SELECT COUNT(*) AS value FROM installment_plans")
                .await,
        )
    }
}
impl Drop for TestApp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

#[tokio::test]
async fn custom_minimum_and_concurrent_schedule_payments_keep_one_real_debt() {
    let app = TestApp::start().await;
    let source = app.account("other", "CNY").await;
    let target = app.account("credit_card", "CNY").await;
    app.force_balance(source, "1000").await;
    let bill = app.bill(target, "300").await;
    let original = app.text(&format!("SELECT amount || '|' || note || '|' || happened_at || '|' || created_at AS value FROM bills WHERE id = {bill}")).await;
    assert_eq!(app.options(target).await["ordinary_cents"], "30000");
    assert_eq!(
        app.post(
            "/repayments",
            &TestApp::fields(source, target, "custom", "30")
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(app.counts().await, (1, 1, 0));
    assert_eq!(app.balance(source).await, "CNY 970.00");
    assert_eq!(app.balance(target).await, "CNY -270.00");
    let minimum = TestApp::minimum(source, target, "30", "27000");
    assert_eq!(
        app.post("/repayments", &minimum).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        app.post("/repayments", &minimum).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(app.counts().await, (2, 1, 1));
    assert_eq!(app.scalar("SELECT COUNT(*) AS value FROM installment_plans WHERE bill_id IS NULL AND repayment_transfer_id IS NOT NULL AND converted_at IS NOT NULL").await, 1);
    assert_eq!(app.balance(source).await, "CNY 940.00");
    assert_eq!(app.balance(target).await, "CNY -240.00");
    let options = app.options(target).await;
    assert_eq!(options["ordinary_cents"], "0");
    assert_eq!(options["plans"][0]["remaining_cents"], "24300");
    let plan = options["plans"][0]["id"].as_i64().unwrap();
    let item = options["plans"][0]["next_item_id"].as_i64().unwrap();
    let minimum_transfer = app
        .scalar("SELECT repayment_transfer_id AS value FROM installment_plans")
        .await;
    assert_eq!(
        app.post(&format!("/transfers/{minimum_transfer}/delete"), &[])
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.post(&format!("/accounts/{source}/delete"), &[])
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(app.counts().await, (2, 1, 1));
    assert_eq!(app.balance(source).await, "CNY 940.00");
    assert_eq!(app.balance(target).await, "CNY -240.00");
    let mut next = TestApp::fields(source, target, "installment_next", "");
    next.extend([("plan_id", plan.to_string()), ("item_id", item.to_string())]);
    let (first, repeated) = tokio::join!(
        app.post("/repayments", &next),
        app.post("/repayments", &next)
    );
    let statuses = [first.status(), repeated.status()];
    assert_eq!(
        statuses
            .iter()
            .filter(|&&status| status == StatusCode::OK)
            .count(),
        1
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|&&status| status == StatusCode::BAD_REQUEST)
            .count(),
        1
    );
    assert_eq!(app.balance(source).await, "CNY 859.00");
    assert_eq!(app.balance(target).await, "CNY -160.00");
    assert_eq!(
        app.post(&format!("/installments/{plan}/cancel-conversion"), &[])
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let options = app.options(target).await;
    assert_eq!(options["plans"][0]["remaining_cents"], "16200");
    let mut all = TestApp::fields(source, target, "installment_all", "");
    all.extend([
        ("plan_id", plan.to_string()),
        ("remaining_cents", "24300".into()),
    ]);
    assert_eq!(
        app.post("/repayments", &all).await.status(),
        StatusCode::BAD_REQUEST
    );
    all.iter_mut()
        .find(|(name, _)| *name == "remaining_cents")
        .unwrap()
        .1 = "16200".into();
    let (first, repeated) =
        tokio::join!(app.post("/repayments", &all), app.post("/repayments", &all));
    let statuses = [first.status(), repeated.status()];
    assert_eq!(
        statuses
            .iter()
            .filter(|&&status| status == StatusCode::OK)
            .count(),
        1
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|&&status| status == StatusCode::BAD_REQUEST)
            .count(),
        1
    );
    assert_eq!(app.balance(source).await, "CNY 697.00");
    assert_eq!(app.balance(target).await, "CNY 0.00");
    assert_eq!(app.counts().await, (5, 4, 1));
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items WHERE paid_at IS NOT NULL")
            .await,
        3
    );
    assert_eq!(app.options(target).await["ordinary_cents"], "0");
    assert_eq!(app.text(&format!("SELECT amount || '|' || note || '|' || happened_at || '|' || created_at AS value FROM bills WHERE id = {bill}")).await, original);
}

#[tokio::test]
async fn repayment_validation_and_insufficient_aggregate_payment_are_atomic() {
    let app = TestApp::start().await;
    let source = app.account("other", "CNY").await;
    let foreign = app.account("other", "USD").await;
    let target = app.account("credit_service", "CNY").await;
    let other_credit = app.account("credit_card", "CNY").await;
    app.force_balance(source, "20").await;
    app.force_balance(foreign, "1000").await;
    app.bill(target, "300").await;
    for (from, to, amount) in [
        (source, target, "30"),
        (foreign, target, "10"),
        (other_credit, target, "10"),
        (source, source, "10"),
        (source, target, "301"),
    ] {
        assert_eq!(
            app.post("/repayments", &TestApp::fields(from, to, "custom", amount))
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    let mut stale = TestApp::minimum(source, target, "10", "29900");
    assert_eq!(
        app.post("/repayments", &stale).await.status(),
        StatusCode::BAD_REQUEST
    );
    stale
        .iter_mut()
        .find(|(name, _)| *name == "ordinary_cents")
        .unwrap()
        .1 = "30000".into();
    stale
        .iter_mut()
        .find(|(name, _)| *name == "happened_at")
        .unwrap()
        .1 = (chrono::Utc::now() + chrono::Duration::days(1))
        .format("%Y-%m-%dT%H:%M")
        .to_string();
    assert_eq!(
        app.post("/repayments", &stale).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(app.counts().await, (0, 1, 0));
    assert_eq!(
        app.post(
            "/repayments",
            &TestApp::minimum(source, target, "10", "30000")
        )
        .await
        .status(),
        StatusCode::OK
    );
    let options = app.options(target).await;
    let plan = options["plans"][0]["id"].as_i64().unwrap();
    let mut all = TestApp::fields(source, target, "installment_all", "");
    all.extend([
        ("plan_id", plan.to_string()),
        (
            "remaining_cents",
            options["plans"][0]["remaining_cents"]
                .as_str()
                .unwrap()
                .into(),
        ),
    ]);
    assert_eq!(
        app.post("/repayments", &all).await.status(),
        StatusCode::BAD_REQUEST
    );
    let mut wrong_plan = TestApp::fields(source, other_credit, "installment_next", "");
    wrong_plan.extend([
        ("plan_id", plan.to_string()),
        (
            "item_id",
            options["plans"][0]["next_item_id"]
                .as_i64()
                .unwrap()
                .to_string(),
        ),
    ]);
    assert_eq!(
        app.post("/repayments", &wrong_plan).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(app.counts().await, (1, 1, 1));
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items WHERE paid_at IS NOT NULL")
            .await,
        0
    );
    assert_eq!(app.balance(source).await, "CNY 10.00");
    assert_eq!(app.balance(target).await, "CNY -290.00");

    // Historical income can make the estimate larger than the actual debt.
    // Never turn that estimate into a second, phantom loan.
    app.bill(other_credit, "300").await;
    assert_eq!(
        app.post(
            "/bills",
            &[
                ("account_id", other_credit.to_string()),
                ("kind", "income".into()),
                ("amount", "250".into()),
                ("category", "工资".into()),
                ("note", String::new()),
                (
                    "happened_at",
                    (chrono::Utc::now() - chrono::Duration::minutes(1))
                        .format("%Y-%m-%dT%H:%M")
                        .to_string()
                ),
            ]
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(app.options(other_credit).await["ordinary_cents"], "5000");
    assert_eq!(app.balance(other_credit).await, "CNY -50.00");
    let before = app.counts().await;
    assert_eq!(
        app.post(
            "/repayments",
            &TestApp::minimum(source, other_credit, "1", "30000")
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(app.counts().await, before);
    assert_eq!(app.balance(other_credit).await, "CNY -50.00");
    assert_eq!(app.balance(source).await, "CNY 10.00");
}

#[tokio::test]
async fn native_forms_and_unused_conversion_cancel_preserve_the_real_minimum_payment() {
    let app = TestApp::start().await;
    let source = app.account("other", "CNY").await;
    let target = app.account("credit_card", "CNY").await;
    app.force_balance(source, "100").await;
    app.bill(target, "300").await;
    let response = app
        .client
        .post(format!("{}/repayments", app.url))
        .header(header::COOKIE, &app.cookie)
        .form(&TestApp::minimum(source, target, "30", "30000"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/dashboard");
    let options = app.options(target).await;
    let plan = options["plans"][0]["id"].as_i64().unwrap();
    let transfer = app
        .scalar("SELECT repayment_transfer_id AS value FROM installment_plans")
        .await;
    assert_eq!(
        app.post(&format!("/installments/{plan}/cancel-conversion"), &[])
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(app.counts().await, (1, 1, 0));
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items")
            .await,
        0
    );
    assert_eq!(app.balance(source).await, "CNY 70.00");
    assert_eq!(app.balance(target).await, "CNY -270.00");
    assert_eq!(app.options(target).await["ordinary_cents"], "27000");
    assert_eq!(
        app.post(&format!("/transfers/{transfer}/delete"), &[])
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(app.balance(source).await, "CNY 100.00");
    assert_eq!(app.balance(target).await, "CNY -300.00");
}

#[tokio::test]
async fn card_overpayment_is_real_cash_without_income_and_service_still_cannot_overpay() {
    let app = TestApp::start().await;
    let source = app.account("other", "CNY").await;
    let card = app.account("credit_card", "CNY").await;
    let service = app.account("credit_service", "CNY").await;
    app.force_balance(source, "100").await;
    for amount in ["30", "20"] {
        assert_eq!(
            app.post(
                "/repayments",
                &TestApp::fields(source, card, "custom", amount)
            )
            .await
            .status(),
            StatusCode::OK
        );
    }
    assert_eq!(app.balance(source).await, "CNY 50.00");
    assert_eq!(app.balance(card).await, "CNY 50.00");
    assert_eq!(app.counts().await, (2, 0, 0));
    for (target, amount) in [(card, "51"), (service, "1")] {
        assert_eq!(
            app.post(
                "/repayments",
                &TestApp::fields(source, target, "custom", amount)
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        app.post("/repayments", &TestApp::minimum(source, card, "1", "0"))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(app.counts().await, (2, 0, 0));
    app.bill(service, "25").await;
    assert_eq!(
        app.post(
            "/repayments",
            &TestApp::fields(source, service, "custom", "26")
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.post(
            "/repayments",
            &TestApp::fields(source, service, "custom", "25")
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(app.balance(source).await, "CNY 25.00");
    assert_eq!(app.balance(card).await, "CNY 50.00");
    assert_eq!(app.balance(service).await, "CNY 0.00");
    assert_eq!(app.counts().await, (3, 1, 0));
}

#[tokio::test]
async fn custom_repayment_pays_only_the_current_billing_cycle_installment() {
    use chrono::Datelike;

    let app = TestApp::start().await;
    let source = app.account("other", "CNY").await;
    let today = chrono::Utc::now().date_naive();
    let card = app
        .account_with_billing("credit_card", "CNY", today.day().min(28) as i32)
        .await;
    app.force_balance(source, "5000").await;
    app.installment_bill(card, "1200", today + chrono::Duration::days(3))
        .await;

    let before = app.options(card).await;
    assert_eq!(before["plans"][0]["remaining_cents"], "120000");
    assert_eq!(before["plans"][0]["next_cents"], "40000");

    assert_eq!(
        app.post(
            "/repayments",
            &TestApp::fields(source, card, "custom", "400")
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(app.balance(source).await, "CNY 4600.00");
    assert_eq!(app.balance(card).await, "CNY -800.00");
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items WHERE paid_at IS NOT NULL")
            .await,
        1
    );
    let after = app.options(card).await;
    assert_eq!(after["plans"][0]["remaining_cents"], "80000");
    assert_eq!(after["plans"][0]["next_cents"], "40000");
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items WHERE paid_at IS NULL")
            .await,
        2
    );
}

#[tokio::test]
async fn overpayment_pays_current_and_pending_installments_but_not_future() {
    use chrono::Datelike;

    let app = TestApp::start().await;
    let source = app.account("other", "CNY").await;
    let today = chrono::Utc::now().date_naive();
    let card = app
        .account_with_billing("credit_card", "CNY", today.day().min(28) as i32)
        .await;
    app.force_balance(source, "5000").await;
    app.installment_bill(card, "1200", today + chrono::Duration::days(3))
        .await;

    let dashboard = app.get("/dashboard").await.text().await.unwrap();
    assert!(dashboard.contains("未出账总额"));
    assert!(dashboard.contains("待出账分期"));
    assert!(dashboard.contains("CNY 400.00"));

    assert_eq!(
        app.post(
            "/repayments",
            &TestApp::fields(source, card, "custom", "800")
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(app.balance(source).await, "CNY 4200.00");
    assert_eq!(app.balance(card).await, "CNY -400.00");
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items WHERE paid_at IS NOT NULL")
            .await,
        2
    );
    let after = app.options(card).await;
    assert_eq!(after["plans"][0]["remaining_cents"], "40000");
    assert_eq!(after["plans"][0]["next_cents"], "40000");
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items WHERE paid_at IS NULL")
            .await,
        1
    );

    let dashboard = app.get("/dashboard").await.text().await.unwrap();
    assert!(dashboard.contains("未出账总额"));
    assert!(dashboard.contains("待出账分期"));
    assert!(dashboard.contains("CNY 400.00"));
    assert!(dashboard.contains("普通消费 CNY 0.00 · 待出账分期 CNY 0.00"));
}

#[tokio::test]
async fn stock_reconcile_prompts_previews_and_only_changes_after_confirmation() {
    use chrono::Datelike;

    let app = TestApp::start().await;
    let today = chrono::Utc::now().date_naive();
    let card = app
        .account_with_billing("credit_card", "CNY", today.day().min(28) as i32)
        .await;
    app.installment_bill(card, "1200", today + chrono::Duration::days(3))
        .await;
    assert_eq!(
        app.post(
            &format!("/accounts/{card}/balance"),
            &[("balance", "-286.42".into())]
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );

    let dashboard = app.get("/dashboard").await.text().await.unwrap();
    assert!(dashboard.contains("检测到历史分期数据可能需要核对"));
    assert!(dashboard.contains("/installments/reconcile"));

    let preview = app.get("/installments/reconcile").await;
    assert_eq!(preview.status(), StatusCode::OK);
    let before = preview.text().await.unwrap();
    assert!(before.contains("改前"));
    assert!(before.contains("改后"));
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items WHERE paid_at IS NOT NULL")
            .await,
        0
    );
    assert_eq!(app.balance(card).await, "CNY -286.42");
    assert_eq!(
        app.post("/installments/reconcile/apply", &[])
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items WHERE paid_at IS NOT NULL")
            .await,
        0
    );

    let applied = app
        .post(
            "/installments/reconcile/apply",
            &[("confirm", "true".into())],
        )
        .await;
    assert_eq!(applied.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items WHERE paid_at IS NOT NULL")
            .await,
        2
    );
    assert_eq!(app.balance(card).await, "CNY -286.42");
    assert_eq!(
        app.text("SELECT installment_reconcile_state AS value FROM meta WHERE id = 1")
            .await,
        "done"
    );

    let preview = app
        .get("/installments/reconcile")
        .await
        .text()
        .await
        .unwrap();
    assert!(preview.contains("没有发现需要迁移的历史分期"));
    let dashboard = app.get("/dashboard").await.text().await.unwrap();
    assert!(!dashboard.contains("检测到历史分期数据可能需要核对"));
}

#[tokio::test]
async fn far_future_installment_is_not_in_the_unbilled_total() {
    let app = TestApp::start().await;
    let today = chrono::Utc::now().date_naive();
    let card = app.account_with_billing("credit_card", "CNY", 5).await;
    let first_due = today.checked_add_months(chrono::Months::new(3)).unwrap();
    app.installment_bill(card, "1200", first_due).await;

    let dashboard = app.get("/dashboard").await.text().await.unwrap();
    assert!(dashboard.contains("未出账总额"));
    assert!(dashboard.contains("普通消费 CNY 0.00 · 待出账分期 CNY 0.00"));
    assert!(dashboard.contains("CNY 1200.00"));
}

#[tokio::test]
async fn installment_periods_can_be_edited_and_update_the_original_bill() {
    use chrono::Datelike;

    let app = TestApp::start().await;
    let today = chrono::Utc::now().date_naive();
    let card = app
        .account_with_billing("credit_card", "CNY", today.day().min(28) as i32)
        .await;
    app.installment_bill(card, "982.83", today + chrono::Duration::days(3))
        .await;
    let item1 = app
        .scalar("SELECT MIN(id) AS value FROM installment_items")
        .await;
    let item2 = app
        .scalar("SELECT MAX(id) AS value FROM installment_items WHERE sequence = 2")
        .await;
    let item3 = app
        .scalar("SELECT MAX(id) AS value FROM installment_items WHERE sequence = 3")
        .await;

    let detail = app.get("/installments/1").await.text().await.unwrap();
    assert!(detail.contains("已入账"));
    assert!(detail.contains("即将入账"));
    assert!(detail.contains("未入账"));
    assert!(detail.contains("修改金额"));

    assert_eq!(
        app.post(
            &format!("/installments/1/items/{item1}/amount"),
            &[("amount", "300.00".into())]
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(app.balance(card).await, "CNY -955.22");
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM balance_adjustments")
            .await,
        0
    );

    assert_eq!(
        app.post(
            &format!("/installments/1/items/{item2}/amount"),
            &[("amount", "350.00".into())]
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(app.balance(card).await, "CNY -977.61");
    let dashboard = app.get("/dashboard").await.text().await.unwrap();
    assert!(dashboard.contains("普通消费 CNY 0.00"));

    assert_eq!(
        app.post(
            &format!("/installments/1/items/{item3}/amount"),
            &[("amount", "400.00".into())]
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(app.balance(card).await, "CNY -1050.00");
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM balance_adjustments")
            .await,
        0
    );

    let detail = app.get("/installments/1").await.text().await.unwrap();
    assert!(detail.contains("CNY 300.00"));
    assert!(detail.contains("CNY 350.00"));
    assert!(detail.contains("CNY 400.00"));
}

#[tokio::test]
async fn paid_installment_period_amount_can_be_edited_without_undo() {
    use chrono::Datelike;

    let app = TestApp::start().await;
    let source = app.account("other", "CNY").await;
    let today = chrono::Utc::now().date_naive();
    let card = app
        .account_with_billing("credit_card", "CNY", today.day().min(28) as i32)
        .await;
    app.force_balance(source, "5000").await;
    app.installment_bill(card, "982.83", today + chrono::Duration::days(3))
        .await;
    assert_eq!(
        app.post(
            "/repayments",
            &TestApp::fields(source, card, "custom", "327.61")
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items WHERE paid_at IS NOT NULL")
            .await,
        1
    );
    let item = app
        .scalar("SELECT MIN(id) AS value FROM installment_items")
        .await;
    assert_eq!(app.balance(card).await, "CNY -655.22");

    let detail = app.get("/installments/1").await.text().await.unwrap();
    assert!(detail.contains("已还"));
    assert!(detail.contains("修改金额"));

    assert_eq!(
        app.post(
            &format!("/installments/1/items/{item}/amount"),
            &[("amount", "300.00".into())]
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(app.balance(card).await, "CNY -627.61");
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items WHERE paid_at IS NOT NULL")
            .await,
        1
    );
}

#[tokio::test]
async fn dashboard_derives_unbilled_from_debt_and_installments() {
    let app = TestApp::start().await;
    let card = app.account_with_billing("credit_card", "CNY", 11).await;
    app.installment_bill(
        card,
        "982.83",
        chrono::Utc::now().date_naive() + chrono::Duration::days(3),
    )
    .await;
    app.bill(card, "240.15").await;
    app.db
        .execute(Statement::from_string(
            DbBackend::Sqlite,
            "UPDATE installment_items SET paid_at = '2026-11-26T00:00:00+00:00' WHERE sequence <= 2"
                .to_owned(),
        ))
        .await
        .unwrap();

    let dashboard = app.get("/dashboard").await.text().await.unwrap();
    assert_eq!(app.balance(card).await, "CNY -1222.98");
    assert!(dashboard.contains("普通消费 CNY 895.37"));
    assert!(dashboard.contains("分期剩余本金"));
    assert!(dashboard.contains("CNY 327.61"));
}

#[tokio::test]
async fn rejects_future_and_pre_1970_bill_times() {
    let app = TestApp::start().await;
    let account = app.account_with_billing("credit_card", "CNY", 1).await;
    let base = [
        ("account_id", account.to_string()),
        ("kind", "expense".into()),
        ("amount", "1.00".into()),
        ("category", "餐饮".into()),
        ("note", String::new()),
    ];
    let future = (chrono::Utc::now() + chrono::Duration::hours(1))
        .format("%Y-%m-%dT%H:%M")
        .to_string();
    let mut fields = base.to_vec();
    fields.push(("happened_at", future));
    let response = app.post("/bills", &fields).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let old = (chrono::NaiveDate::from_ymd_opt(1969, 12, 31)
        .unwrap()
        .and_hms_opt(23, 59, 0)
        .unwrap())
    .format("%Y-%m-%dT%H:%M")
    .to_string();
    let mut fields = base.to_vec();
    fields.push(("happened_at", old));
    let response = app.post("/bills", &fields).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let mut fields = base.to_vec();
    fields.push((
        "happened_at",
        (chrono::Utc::now() - chrono::Duration::minutes(1))
            .format("%Y-%m-%dT%H:%M")
            .to_string(),
    ));
    let response = app.post("/bills", &fields).await;
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn savings_requires_a_target_and_freezes_the_linked_account() {
    let app = TestApp::start().await;
    let savings = app.asset_account("CNY").await;
    app.force_balance(savings, "50").await;

    let response = app
        .post(
            "/savings",
            &[
                ("name", "相机".into()),
                ("kind", "item".into()),
                ("target_amount", "80".into()),
                ("account_id", savings.to_string()),
                ("note", String::new()),
                ("auto_enabled", "false".into()),
                ("source_account_id", "0".into()),
                ("amount", String::new()),
                ("cycle", "month".into()),
                ("next_run_at", String::new()),
                (
                    "end_at",
                    (chrono::Utc::now() + chrono::Duration::days(30))
                        .format("%Y-%m-%dT%H:%M")
                        .to_string(),
                ),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let project = app
        .scalar("SELECT MAX(id) AS value FROM savings_projects")
        .await;
    let page = app.get("/savings").await.text().await.unwrap();
    assert!(page.contains("相机"));
    let quick = app.get("/bills/new").await.text().await.unwrap();
    assert!(quick.contains("data-quick-mode=\"savings\""));
    assert!(quick.contains("相机"));
    assert!(page.contains("目标"));
    assert!(page.contains("CNY 80.00"));
    assert!(page.contains("计划结束"));

    let second = app
        .post(
            "/savings",
            &[
                ("name", "备用金".into()),
                ("kind", "fund".into()),
                ("target_amount", "20".into()),
                ("account_id", savings.to_string()),
                ("note", String::new()),
                ("auto_enabled", "false".into()),
                ("amount", String::new()),
                ("cycle", "month".into()),
                ("next_run_at", String::new()),
                ("end_at", String::new()),
            ],
        )
        .await;
    assert_eq!(second.status(), StatusCode::SEE_OTHER);
    let dashboard = app.get("/dashboard").await.text().await.unwrap();
    assert!(dashboard.contains("攒钱项目"));
    assert!(dashboard.contains("相机"));

    let deposited = app
        .post(
            "/savings/deposit",
            &[("project_id", project.to_string()), ("amount", "50".into())],
        )
        .await;
    assert_eq!(deposited.status(), StatusCode::SEE_OTHER);
    assert_eq!(app.balance(savings).await, "CNY 50.00");

    let blocked = app
        .post(
            "/bills",
            &[
                ("account_id", savings.to_string()),
                ("kind", "expense".into()),
                ("amount", "10.00".into()),
                ("category", "餐饮".into()),
                ("note", String::new()),
                (
                    "happened_at",
                    (chrono::Utc::now() - chrono::Duration::minutes(1))
                        .format("%Y-%m-%dT%H:%M")
                        .to_string(),
                ),
            ],
        )
        .await;
    assert_eq!(blocked.status(), StatusCode::BAD_REQUEST);
    assert_eq!(app.balance(savings).await, "CNY 50.00");

    let redeemed = app
        .post(
            &format!("/savings/{project}/redeem"),
            &[
                ("note", "已购买相机".into()),
                ("confirm_redeem", "true".into()),
            ],
        )
        .await;
    assert_eq!(redeemed.status(), StatusCode::SEE_OTHER);
    let page = app.get("/savings").await.text().await.unwrap();
    assert!(page.contains("已兑现，附属账户资金已全部解除冻结"));
    assert_eq!(app.balance(savings).await, "CNY 50.00");

    let spent = app
        .post(
            "/bills",
            &[
                ("account_id", savings.to_string()),
                ("kind", "expense".into()),
                ("amount", "10.00".into()),
                ("category", "餐饮".into()),
                ("note", String::new()),
                (
                    "happened_at",
                    (chrono::Utc::now() - chrono::Duration::minutes(1))
                        .format("%Y-%m-%dT%H:%M")
                        .to_string(),
                ),
            ],
        )
        .await;
    assert_eq!(spent.status(), StatusCode::OK);
    assert_eq!(app.balance(savings).await, "CNY 40.00");
}

#[tokio::test]
async fn credit_service_custom_repayment_covers_billed_installment_and_unbilled_together() {
    use chrono::Datelike;

    let app = TestApp::start().await;
    let source = app.account("other", "CNY").await;
    let today = chrono::Utc::now().date_naive();
    let billing_day = today.day().min(28) as i32;
    let service = app
        .account_with_billing("credit_service", "CNY", billing_day)
        .await;
    app.force_balance(source, "5000").await;
    // 3 期各 400：第 1 期已出账，第 2 期准备出账，第 3 期未来。
    app.installment_bill(service, "1200", today + chrono::Duration::days(3))
        .await;

    // 只有分期、普通欠款为 0 时，花呗自定义还款上限应覆盖已出账+待出账分期（800），不能被锁死为 0。
    let only_inst = app.options(service).await;
    assert_eq!(only_inst["ordinary_cents"], "0");
    assert_eq!(only_inst["due_total_cents"], "40000");
    assert_eq!(only_inst["unbilled_total_cents"], "40000");
    assert_eq!(only_inst["max_custom_cents"], "80000");

    // 补记一笔已出账普通消费 250（happened_at = today - 1 day <= today，若今天==billing_day 则已出账；
    // 即使不是当天，普通消费也会并入 due + unbilled）。
    app.bill(service, "250").await;
    let combined = app.options(service).await;
    assert_eq!(combined["ordinary_cents"], "25000");
    assert_eq!(combined["max_custom_cents"], "105000");

    // 超过 1050 必须拒绝，不让花呗超还。
    assert_eq!(
        app.post(
            "/repayments",
            &TestApp::fields(source, service, "custom", "1051")
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    // 一次性还 1050：自动结清第 1、2 期分期（800）并还清 250 普通消费，仅留第 3 期本金 400。
    assert_eq!(
        app.post(
            "/repayments",
            &TestApp::fields(source, service, "custom", "1050")
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(app.balance(source).await, "CNY 3950.00");
    assert_eq!(app.balance(service).await, "CNY -400.00");
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items WHERE paid_at IS NOT NULL")
            .await,
        2
    );
    let after = app.options(service).await;
    assert_eq!(after["ordinary_cents"], "0");
    assert_eq!(after["due_total_cents"], "0");
    assert_eq!(after["unbilled_total_cents"], "0");
    assert_eq!(after["max_custom_cents"], "0");
}

#[tokio::test]
async fn custom_repayment_settles_multiple_billed_installments_sequentially_and_shows_paid_progress(
) {
    use chrono::Datelike;

    let app = TestApp::start().await;
    let source = app.account("other", "CNY").await;
    let today = chrono::Utc::now().date_naive();
    let billing_day = today.day().min(28) as i32;
    let card = app
        .account_with_billing("credit_card", "CNY", billing_day)
        .await;
    app.force_balance(source, "5000").await;

    // 记一笔已出账普通消费 200（40 天前消费，早已出账）和两笔当期已出账分期（300 与 400）。
    assert_eq!(
        app.post(
            "/bills",
            &[
                ("account_id", card.to_string()),
                ("kind", "expense".into()),
                ("amount", "200".into()),
                ("category", "还款回归消费".into()),
                ("note", "已出账普通".into()),
                (
                    "happened_at",
                    (chrono::Utc::now() - chrono::Duration::days(40))
                        .format("%Y-%m-%dT%H:%M")
                        .to_string(),
                ),
            ],
        )
        .await
        .status(),
        StatusCode::OK
    );
    app.installment_bill(card, "900", today + chrono::Duration::days(3))
        .await;
    app.installment_bill(card, "1200", today + chrono::Duration::days(3))
        .await;

    // 先还 500：覆盖已出账普通消费 200 并按序结清第一笔已出账分期 300！
    assert_eq!(
        app.post(
            "/repayments",
            &TestApp::fields(source, card, "custom", "500")
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items WHERE paid_at IS NOT NULL")
            .await,
        1
    );
    let mid = app.options(card).await;
    assert_eq!(mid["due_total_cents"], "40000");
    assert_eq!(mid["due_billed_cents"], "70000");
    assert_eq!(mid["due_paid_cents"], "30000");

    let dashboard = app.get("/dashboard").await.text().await.unwrap();
    assert!(dashboard.contains("账单原应还"));
    assert!(dashboard.contains("CNY 700.00"));
    assert!(dashboard.contains("CNY 300.00"));
    assert!(dashboard.contains("CNY 400.00"));

    // 再还 400：按序结清第二笔已出账分期 400！
    assert_eq!(
        app.post(
            "/repayments",
            &TestApp::fields(source, card, "custom", "400")
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items WHERE paid_at IS NOT NULL")
            .await,
        2
    );
    let detail = app
        .get(&format!("/accounts/{card}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(detail.contains("账单应还与已还估算"));
    assert!(detail.contains("本期账单已还清"));
    assert!(detail.contains("CNY 700.00"));
}

#[tokio::test]
async fn ordinary_unbilled_refund_does_not_reduce_prior_billed_statement() {
    use chrono::Datelike;

    let app = TestApp::start().await;
    let today = chrono::Utc::now().date_naive();
    // 选昨天为账单日（1..=28），保证今天消费是未出账、40天前消费是已出账。
    let billing_day = if today.day() > 1 {
        (today.day() - 1).min(28) as i32
    } else {
        1
    };
    if today.day() == 1 {
        // 1 号当天 today == billing_day 属于已出账，跳过日历边界；单元测试已固定日期完整覆盖。
        return;
    }
    let card = app
        .account_with_billing("credit_card", "CNY", billing_day)
        .await;
    assert_eq!(
        app.post(
            "/bills",
            &[
                ("account_id", card.to_string()),
                ("kind", "expense".into()),
                ("amount", "500".into()),
                ("category", "还款回归消费".into()),
                ("note", "上期消费".into()),
                (
                    "happened_at",
                    (chrono::Utc::now() - chrono::Duration::days(40))
                        .format("%Y-%m-%dT%H:%M")
                        .to_string(),
                ),
            ],
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.post(
            "/bills",
            &[
                ("account_id", card.to_string()),
                ("kind", "expense".into()),
                ("amount", "300".into()),
                ("category", "还款回归消费".into()),
                ("note", "未出账消费".into()),
                (
                    "happened_at",
                    (chrono::Utc::now() - chrono::Duration::minutes(10))
                        .format("%Y-%m-%dT%H:%M")
                        .to_string(),
                ),
            ],
        )
        .await
        .status(),
        StatusCode::OK
    );
    let unbilled_bill = app.scalar("SELECT MAX(id) AS value FROM bills").await;
    assert_eq!(
        app.post(
            &format!("/bills/{unbilled_bill}/refund"),
            &[
                ("mode", "full".into()),
                ("amount", String::new()),
                (
                    "happened_at",
                    (chrono::Utc::now() - chrono::Duration::minutes(1))
                        .format("%Y-%m-%dT%H:%M")
                        .to_string(),
                ),
                ("note", "未出账全额退款".into()),
            ],
        )
        .await
        .status(),
        StatusCode::OK
    );

    let options = app.options(card).await;
    assert_eq!(options["due_total_cents"], "50000");
    assert_eq!(options["unbilled_total_cents"], "0");
    assert_eq!(options["ordinary_cents"], "50000");
}

#[tokio::test]
async fn credit_card_overpayment_at_zero_or_positive_balance_does_not_settle_installments() {
    use chrono::Datelike;

    let app = TestApp::start().await;
    let source = app.account("other", "CNY").await;
    let today = chrono::Utc::now().date_naive();
    let billing_day = today.day().min(28) as i32;
    let card = app
        .account_with_billing("credit_card", "CNY", billing_day)
        .await;
    app.force_balance(source, "5000").await;
    app.installment_bill(card, "600", today + chrono::Duration::days(3))
        .await;
    // 先把信用卡余额调成正余额 +100（溢缴款），再存 200 溢缴款，不得自动标记未还分期为已还。
    app.force_balance(card, "100").await;
    assert_eq!(
        app.post(
            "/repayments",
            &TestApp::fields(source, card, "custom", "200")
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(app.balance(card).await, "CNY 300.00");
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM installment_items WHERE paid_at IS NOT NULL")
            .await,
        0
    );
    let options = app.options(card).await;
    assert_eq!(options["overpayment_cents"], "30000");
    let dashboard = app.get("/dashboard").await.text().await.unwrap();
    assert!(dashboard.contains("当前溢缴款"));
    assert!(dashboard.contains("CNY 300.00"));
    let detail = app
        .get(&format!("/accounts/{card}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(detail.contains("当前溢缴款"));
    assert!(detail.contains("CNY 300.00"));
}

#[tokio::test]
async fn installment_amount_edit_enforces_credit_limit_and_credit_service_zero_cap() {
    use chrono::Datelike;

    let app = TestApp::start().await;
    let source = app.account("other", "CNY").await;
    let today = chrono::Utc::now().date_naive();
    let billing_day = today.day().min(28) as i32;
    let service = app
        .account_with_billing("credit_service", "CNY", billing_day)
        .await;
    app.force_balance(source, "5000").await;
    app.installment_bill(service, "900", today + chrono::Duration::days(3))
        .await;
    let item1 = app
        .scalar("SELECT MIN(id) AS value FROM installment_items")
        .await;

    // 调高期次金额使余额跌破 -10000（授信额度 10000）必须拒绝。
    assert_eq!(
        app.post(
            &format!("/installments/1/items/{item1}/amount"),
            &[("amount", "10000.00".into())]
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(app.balance(service).await, "CNY -900.00");

    // 全部结清后再把已还期回调低金额，会使信贷服务余额大于 0，必须拒绝。
    let options = app.options(service).await;
    let plan = options["plans"][0]["id"].as_i64().unwrap();
    let mut all = TestApp::fields(source, service, "installment_all", "");
    all.extend([
        ("plan_id", plan.to_string()),
        ("remaining_cents", "90000".into()),
    ]);
    assert_eq!(app.post("/repayments", &all).await.status(), StatusCode::OK);
    assert_eq!(app.balance(service).await, "CNY 0.00");
    assert_eq!(
        app.post(
            &format!("/installments/1/items/{item1}/amount"),
            &[("amount", "200.00".into())]
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(app.balance(service).await, "CNY 0.00");
}

#[tokio::test]
async fn billing_cutoff_modes_configure_and_split_billed_and_unbilled_accurately() {
    use chrono::Datelike;

    let app = TestApp::start().await;
    let now = chrono::Utc::now();
    let today = now.date_naive();
    if today.day() > 28 {
        // 仅在 1..=28 日做同日账单日端到端测试；月末钳制已在单元测试中完整覆盖。
        return;
    }
    let billing_day = today.day() as i32;
    let card = app
        .account_with_billing("credit_card", "CNY", billing_day)
        .await;
    // 新建账户默认 next_cycle：今天（账单日当天）的普通消费应计入未出账，而分期第 1 期已出账。
    app.installment_bill(card, "900", today + chrono::Duration::days(3))
        .await;
    let same_day_bill_time = today
        .and_hms_opt(0, 5, 0)
        .unwrap()
        .min(now.naive_utc() - chrono::Duration::minutes(1))
        .format("%Y-%m-%dT%H:%M")
        .to_string();
    assert_eq!(
        app.post(
            "/bills",
            &[
                ("account_id", card.to_string()),
                ("kind", "expense".into()),
                ("amount", "120".into()),
                ("category", "还款回归消费".into()),
                ("note", "账单日当天消费".into()),
                ("happened_at", same_day_bill_time),
            ],
        )
        .await
        .status(),
        StatusCode::OK
    );

    let next_opts = app.options(card).await;
    assert_eq!(next_opts["due_ordinary_cents"], "0");
    assert_eq!(next_opts["due_installment_cents"], "30000");
    assert_eq!(next_opts["due_total_cents"], "30000");
    assert_eq!(next_opts["unbilled_ordinary_cents"], "12000");
    assert_eq!(next_opts["unbilled_installment_cents"], "30000");
    assert_eq!(next_opts["unbilled_total_cents"], "42000");

    // 非法截止时间必须拒绝。
    let edit_fields = |mode: &str, cutoff_time: &str| {
        vec![
            ("name", "割接测试卡".into()),
            ("account_kind", "credit_card".into()),
            ("currency", "CNY".into()),
            ("card_number", String::new()),
            ("account_username", String::new()),
            ("credit_limit", "10000".into()),
            ("billing_day", billing_day.to_string()),
            ("billing_day_effective", "immediate".into()),
            ("repayment_day", "20".into()),
            ("billing_cutoff_mode", mode.into()),
            ("billing_cutoff_time", cutoff_time.into()),
            ("transfer_fee_rate", "0".into()),
            ("note", String::new()),
        ]
    };
    assert_eq!(
        app.post(
            &format!("/accounts/{card}/edit"),
            &edit_fields("cutoff_time", "99:99")
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    // 切换为 current_cycle（当天计入本期）：同一笔 120 元立刻归入已出账普通消费。
    assert_eq!(
        app.post(
            &format!("/accounts/{card}/edit"),
            &edit_fields("current_cycle", "")
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let current_opts = app.options(card).await;
    assert_eq!(current_opts["due_ordinary_cents"], "12000");
    assert_eq!(current_opts["due_installment_cents"], "30000");
    assert_eq!(current_opts["due_total_cents"], "42000");
    assert_eq!(current_opts["unbilled_ordinary_cents"], "0");
    assert_eq!(current_opts["unbilled_installment_cents"], "30000");
    assert_eq!(current_opts["unbilled_total_cents"], "30000");

    // 切换为 cutoff_time = 00:00（当天 00:00 起计入下期）：回到未出账。
    assert_eq!(
        app.post(
            &format!("/accounts/{card}/edit"),
            &edit_fields("cutoff_time", "00:00")
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let cutoff_opts = app.options(card).await;
    assert_eq!(cutoff_opts["due_ordinary_cents"], "0");
    assert_eq!(cutoff_opts["unbilled_ordinary_cents"], "12000");

    // 模拟旧库空 billing_cutoff_mode：存量信用卡保留 current_cycle，存量信贷服务默认 next_cycle。
    app.db
        .execute(Statement::from_string(
            DbBackend::Sqlite,
            format!(
                "UPDATE account_details SET billing_cutoff_mode = '', billing_cutoff_time = '' WHERE account_id = {card}"
            ),
        ))
        .await
        .unwrap();
    let legacy_card_opts = app.options(card).await;
    assert_eq!(legacy_card_opts["due_ordinary_cents"], "12000");
    assert_eq!(legacy_card_opts["unbilled_ordinary_cents"], "0");

    let service = app
        .account_with_billing("credit_service", "CNY", billing_day)
        .await;
    app.db
        .execute(Statement::from_string(
            DbBackend::Sqlite,
            format!(
                "UPDATE account_details SET billing_cutoff_mode = '', billing_cutoff_time = '' WHERE account_id = {service}"
            ),
        ))
        .await
        .unwrap();
    let same_day_service_time = today
        .and_hms_opt(0, 5, 0)
        .unwrap()
        .min(now.naive_utc() - chrono::Duration::minutes(1))
        .format("%Y-%m-%dT%H:%M")
        .to_string();
    assert_eq!(
        app.post(
            "/bills",
            &[
                ("account_id", service.to_string()),
                ("kind", "expense".into()),
                ("amount", "88".into()),
                ("category", "还款回归消费".into()),
                ("note", "存量花呗账单日消费".into()),
                ("happened_at", same_day_service_time),
            ],
        )
        .await
        .status(),
        StatusCode::OK
    );
    let legacy_service_opts = app.options(service).await;
    assert_eq!(legacy_service_opts["due_ordinary_cents"], "0");
    assert_eq!(legacy_service_opts["unbilled_ordinary_cents"], "8800");

    let service_detail = app
        .get(&format!("/accounts/{service}"))
        .await
        .text()
        .await
        .unwrap();
    let card_detail = app
        .get(&format!("/accounts/{card}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(service_detail.contains("账单日当天计入下期"));
    assert!(card_detail.contains("账单日当天计入本期"));
}

#[tokio::test]
async fn savings_switch_account_transfers_frozen_funds_and_accounts_page_shows_available_and_total()
{
    let app = TestApp::start().await;
    let acc_a = app.asset_account("CNY").await;
    let acc_b = app.asset_account("CNY").await;
    let acc_usd = app.asset_account("USD").await;
    let card = app.account("credit_card", "CNY").await;
    app.force_balance(acc_a, "200").await;
    app.force_balance(acc_b, "30").await;

    // 在 acc_a 上创建两个共用账户的攒钱项目：P1（资金目标 100）和 P2（实体物品 80）。
    for (name, kind, target) in [("应急金", "fund", "100"), ("耳机", "item", "80")] {
        assert_eq!(
            app.post(
                "/savings",
                &[
                    ("name", name.into()),
                    ("kind", kind.into()),
                    ("target_amount", target.into()),
                    ("account_id", acc_a.to_string()),
                    ("note", String::new()),
                    ("auto_enabled", "false".into()),
                    ("amount", String::new()),
                    ("cycle", "month".into()),
                    ("next_run_at", String::new()),
                    ("end_at", String::new()),
                ],
            )
            .await
            .status(),
            StatusCode::SEE_OTHER
        );
    }
    let p1 = app
        .scalar("SELECT MIN(id) AS value FROM savings_projects")
        .await;
    let p2 = app
        .scalar("SELECT MAX(id) AS value FROM savings_projects")
        .await;

    // P1 存入 60，P2 存入 50；总冻结 110，acc_a 可用余额剩 90。
    assert_eq!(
        app.post(
            "/savings/deposit",
            &[("project_id", p1.to_string()), ("amount", "60".into())]
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        app.post(
            "/savings/deposit",
            &[("project_id", p2.to_string()), ("amount", "50".into())]
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    // 多项目共享账户校验：P2 再试图存 100（超出剩余未冻结余额 90）必须拒绝。
    assert_eq!(
        app.post(
            "/savings/deposit",
            &[("project_id", p2.to_string()), ("amount", "100".into())]
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    // 验证 /accounts 列表页和 /accounts/{acc_a} 详情页均展示可用金额与实际总金额。
    let accounts_page = app.get("/accounts").await.text().await.unwrap();
    assert!(accounts_page.contains("可用金额"));
    assert!(accounts_page.contains("实际总金额"));
    assert!(accounts_page.contains("CNY 90.00"));
    assert!(accounts_page.contains("CNY 200.00"));
    assert!(accounts_page.contains("冻结 CNY 110.00"));

    let detail_a = app
        .get(&format!("/accounts/{acc_a}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(detail_a.contains("可用金额"));
    assert!(detail_a.contains("实际总金额"));
    assert!(detail_a.contains("CNY 90.00"));
    assert!(detail_a.contains("CNY 200.00"));
    assert!(detail_a.contains("攒钱冻结 CNY 110.00"));

    let edit_fields = |target_account: i64| {
        vec![
            ("name", "应急金".into()),
            ("kind", "fund".into()),
            ("target_amount", "100".into()),
            ("account_id", target_account.to_string()),
            ("note", "切换到 B".into()),
            ("auto_enabled", "false".into()),
            ("amount", String::new()),
            ("cycle", "month".into()),
            ("next_run_at", String::new()),
            ("end_at", String::new()),
        ]
    };

    // 切换到异币种账户或信用账户必须拒绝。
    assert_eq!(
        app.post(&format!("/savings/{p1}/edit"), &edit_fields(acc_usd))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.post(&format!("/savings/{p1}/edit"), &edit_fields(card))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM transfers").await,
        0
    );

    // 切换 P1（已冻结 60，目标 100）到同币种账户 acc_b：自动转账 60，且不会误判目标达成。
    assert_eq!(
        app.post(&format!("/savings/{p1}/edit"), &edit_fields(acc_b))
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM transfers").await,
        1
    );
    assert_eq!(
        app.text(&format!(
            "SELECT status AS value FROM savings_projects WHERE id = {p1}"
        ))
        .await,
        "active"
    );
    assert_eq!(
        app.scalar(&format!(
            "SELECT account_id AS value FROM savings_projects WHERE id = {p1}"
        ))
        .await,
        acc_b
    );

    // 切换后：acc_a 总 140（冻 50，可用 90）；acc_b 总 90（冻 60，可用 30）。
    assert_eq!(app.balance(acc_a).await, "CNY 140.00");
    assert_eq!(app.balance(acc_b).await, "CNY 90.00");
    let summary_a = app
        .get(&format!("/accounts/{acc_a}/balance-summary"))
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(summary_a["balance"], "CNY 140.00");
    assert_eq!(summary_a["available_balance"], "CNY 90.00");
    assert_eq!(summary_a["reserved_balance"], "CNY 50.00");
    let summary_b = app
        .get(&format!("/accounts/{acc_b}/balance-summary"))
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(summary_b["balance"], "CNY 90.00");
    assert_eq!(summary_b["available_balance"], "CNY 30.00");
    assert_eq!(summary_b["reserved_balance"], "CNY 60.00");

    // 新账户 acc_b 冻结的 60 不可被普通支出动用：花 40 必须拒绝，花 20 允许。
    let over_spend = app
        .post(
            "/bills",
            &[
                ("account_id", acc_b.to_string()),
                ("kind", "expense".into()),
                ("amount", "40".into()),
                ("category", "还款回归消费".into()),
                ("note", String::new()),
                (
                    "happened_at",
                    (chrono::Utc::now() - chrono::Duration::minutes(1))
                        .format("%Y-%m-%dT%H:%M")
                        .to_string(),
                ),
            ],
        )
        .await;
    assert_eq!(over_spend.status(), StatusCode::BAD_REQUEST);

    let ok_spend = app
        .post(
            "/bills",
            &[
                ("account_id", acc_b.to_string()),
                ("kind", "expense".into()),
                ("amount", "20".into()),
                ("category", "还款回归消费".into()),
                ("note", String::new()),
                (
                    "happened_at",
                    (chrono::Utc::now() - chrono::Duration::minutes(1))
                        .format("%Y-%m-%dT%H:%M")
                        .to_string(),
                ),
            ],
        )
        .await;
    assert_eq!(ok_spend.status(), StatusCode::OK);
    assert_eq!(app.balance(acc_b).await, "CNY 70.00");

    // 删除该笔自动转账会使 acc_b 跌破冻结金额 60，必须拒绝。
    let transfer_id = app.scalar("SELECT MAX(id) AS value FROM transfers").await;
    assert_eq!(
        app.post(&format!("/transfers/{transfer_id}/delete"), &[])
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );

    // 切换一个冻结金额为 0 的攒钱项目，不应产生多余的零金额转账。
    assert_eq!(
        app.post(
            "/savings",
            &[
                ("name", "零冻结计划".into()),
                ("kind", "item".into()),
                ("target_amount", "50".into()),
                ("account_id", acc_a.to_string()),
                ("note", String::new()),
                ("auto_enabled", "false".into()),
                ("amount", String::new()),
                ("cycle", "month".into()),
                ("next_run_at", String::new()),
                ("end_at", String::new()),
            ],
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let p3 = app
        .scalar("SELECT MAX(id) AS value FROM savings_projects")
        .await;
    assert_eq!(
        app.post(
            &format!("/savings/{p3}/edit"),
            &[
                ("name", "零冻结计划".into()),
                ("kind", "item".into()),
                ("target_amount", "50".into()),
                ("account_id", acc_b.to_string()),
                ("note", String::new()),
                ("auto_enabled", "false".into()),
                ("amount", String::new()),
                ("cycle", "month".into()),
                ("next_run_at", String::new()),
                ("end_at", String::new()),
            ],
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM transfers").await,
        1
    );
    assert_eq!(
        app.scalar(&format!(
            "SELECT account_id AS value FROM savings_projects WHERE id = {p3}"
        ))
        .await,
        acc_b
    );
}

#[tokio::test]
async fn entry_time_lock_defaults_to_two_weeks_and_is_configurable() {
    let app = TestApp::start_with_default_lock().await;
    let cash = app.asset_account("CNY").await;
    let bank = app.asset_account("CNY").await;
    app.force_balance(cash, "1000").await;

    let settings_html = app.get("/settings").await.text().await.unwrap();
    assert!(settings_html.contains("记账时间锁定"));
    assert!(settings_html.contains("value=\"14\""));

    let now = chrono::Utc::now();
    let days_ago = |d: i64| {
        (now - chrono::Duration::days(d))
            .format("%Y-%m-%dT%H:%M")
            .to_string()
    };

    // 默认 14 天锁定：15 天前的消费和转账都被拦截，13 天前允许。
    let blocked_bill = app
        .post(
            "/bills",
            &[
                ("account_id", cash.to_string()),
                ("kind", "expense".into()),
                ("amount", "10".into()),
                ("category", "还款回归消费".into()),
                ("note", "超期拦截".into()),
                ("happened_at", days_ago(15)),
            ],
        )
        .await;
    assert_eq!(blocked_bill.status(), StatusCode::BAD_REQUEST);

    let blocked_transfer = app
        .post(
            "/transfers",
            &[
                ("from_account_id", cash.to_string()),
                ("to_account_id", bank.to_string()),
                ("amount", "10".into()),
                ("happened_at", days_ago(15)),
                ("note", String::new()),
            ],
        )
        .await;
    assert_eq!(blocked_transfer.status(), StatusCode::BAD_REQUEST);

    let allowed_bill = app
        .post(
            "/bills",
            &[
                ("account_id", cash.to_string()),
                ("kind", "expense".into()),
                ("amount", "10".into()),
                ("category", "还款回归消费".into()),
                ("note", "两周内允许".into()),
                ("happened_at", days_ago(13)),
            ],
        )
        .await;
    assert_eq!(allowed_bill.status(), StatusCode::OK);

    // 调整为 30 天：25 天前允许，35 天前仍拦截。
    assert_eq!(
        app.post(
            "/settings/time-lock",
            &[("entry_time_lock_days", "30".into())]
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let allowed_25 = app
        .post(
            "/bills",
            &[
                ("account_id", cash.to_string()),
                ("kind", "expense".into()),
                ("amount", "12".into()),
                ("category", "还款回归消费".into()),
                ("note", "25天前".into()),
                ("happened_at", days_ago(25)),
            ],
        )
        .await;
    assert_eq!(allowed_25.status(), StatusCode::OK);
    let old_bill_id = app.scalar("SELECT MAX(id) AS value FROM bills").await;

    let blocked_35 = app
        .post(
            "/bills",
            &[
                ("account_id", cash.to_string()),
                ("kind", "expense".into()),
                ("amount", "12".into()),
                ("category", "还款回归消费".into()),
                ("note", "35天前".into()),
                ("happened_at", days_ago(35)),
            ],
        )
        .await;
    assert_eq!(blocked_35.status(), StatusCode::BAD_REQUEST);

    // 调回 14 天后：不改时间地编辑 25 天前的历史账单必须放行，但改其时间为 26 天前须拦截。
    assert_eq!(
        app.post(
            "/settings/time-lock",
            &[("entry_time_lock_days", "14".into())]
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let edit_keep_time = app
        .post(
            &format!("/bills/{old_bill_id}/edit"),
            &[
                ("account_id", cash.to_string()),
                ("kind", "expense".into()),
                ("amount", "12".into()),
                ("category", "还款回归消费".into()),
                ("note", "只改备注".into()),
                ("happened_at", days_ago(25)),
            ],
        )
        .await;
    assert_eq!(edit_keep_time.status(), StatusCode::SEE_OTHER);

    let edit_older_time = app
        .post(
            &format!("/bills/{old_bill_id}/edit"),
            &[
                ("account_id", cash.to_string()),
                ("kind", "expense".into()),
                ("amount", "12".into()),
                ("category", "还款回归消费".into()),
                ("note", "改更早时间".into()),
                ("happened_at", days_ago(26)),
            ],
        )
        .await;
    assert_eq!(edit_older_time.status(), StatusCode::BAD_REQUEST);

    // 设为 0 关闭锁定：90 天前允许。
    assert_eq!(
        app.post(
            "/settings/time-lock",
            &[("entry_time_lock_days", "0".into())]
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let allowed_90 = app
        .post(
            "/bills",
            &[
                ("account_id", cash.to_string()),
                ("kind", "expense".into()),
                ("amount", "15".into()),
                ("category", "还款回归消费".into()),
                ("note", "关闭锁定".into()),
                ("happened_at", days_ago(90)),
            ],
        )
        .await;
    assert_eq!(allowed_90.status(), StatusCode::OK);
}

#[tokio::test]
async fn dashboard_displays_net_liquid_and_without_installments_assets() {
    let app = TestApp::start().await;
    let cash = app.asset_account("CNY").await;
    app.force_balance(cash, "10000").await;

    // 攒钱冻结 2000，cash 可用变为 8000。
    assert_eq!(
        app.post(
            "/savings",
            &[
                ("name", "旅行基金".into()),
                ("kind", "fund".into()),
                ("target_amount", "5000".into()),
                ("account_id", cash.to_string()),
                ("note", String::new()),
                ("auto_enabled", "false".into()),
                ("amount", String::new()),
                ("cycle", "month".into()),
                ("next_run_at", String::new()),
                ("end_at", String::new()),
            ],
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let project = app
        .scalar("SELECT MAX(id) AS value FROM savings_projects")
        .await;
    assert_eq!(
        app.post(
            "/savings/deposit",
            &[
                ("project_id", project.to_string()),
                ("amount", "2000".into())
            ]
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );

    // 投资分组 + 基金持仓 5000（从现金转入，避免覆盖估值）：计入净资产和不含分期资产，但不计入可流动资产。
    app.force_balance(cash, "15000").await;
    let _inv_root = app.account("investment", "CNY").await;
    let fund = app
        .scalar("SELECT MAX(id) AS value FROM accounts WHERE kind = 'investment_fund'")
        .await;
    assert_eq!(
        app.post(
            "/transfers",
            &[
                ("from_account_id", cash.to_string()),
                ("to_account_id", fund.to_string()),
                ("amount", "5000".into()),
                ("to_amount", String::new()),
                ("fee_rate", "0".into()),
                ("note", "买入基金".into()),
                (
                    "happened_at",
                    (chrono::Utc::now() - chrono::Duration::hours(2))
                        .format("%Y-%m-%dT%H:%M")
                        .to_string(),
                ),
            ],
        )
        .await
        .status(),
        StatusCode::OK
    );

    // 0 额信用卡存入 300 溢缴款：计入净资产、可流动资产和不含分期资产。
    assert_eq!(
        app.post(
            "/accounts",
            &[
                ("name", "零额信用卡".into()),
                ("account_kind", "credit_card".into()),
                ("currency", "CNY".into()),
                ("card_number", "6222000000009999".into()),
                ("account_username", String::new()),
                ("credit_limit", "0".into()),
                ("billing_day", "1".into()),
                ("repayment_day", "20".into()),
                ("note", String::new()),
                ("transfer_fee_rate", "0".into()),
            ],
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let zero_card = app.scalar("SELECT MAX(id) AS value FROM accounts").await;
    app.force_balance(zero_card, "300").await;

    // 信贷服务：普通消费 500 + 3 期分期 1500（总负债 2000）。
    let huabei = app.account("credit_service", "CNY").await;
    app.bill(huabei, "500").await;
    let first_due = chrono::Utc::now().date_naive() + chrono::Duration::days(15);
    app.installment_bill(huabei, "1500", first_due).await;

    // 期望：
    // 净资产 = 10000 + 5000 + 300 - 2000 = 13300.00
    // 可流动资产 = (10000 - 2000) + 300 = 8300.00
    // 不含分期资产 = 13300 + 1500 = 14800.00
    let html = app.get("/dashboard").await.text().await.unwrap();
    assert!(html.contains("净资产"), "{html}");
    assert!(html.contains("可流动资产"), "{html}");
    assert!(html.contains("不含分期资产"), "{html}");
    assert!(html.contains("CNY 13300.00"), "{html}");
    assert!(html.contains("CNY 8300.00"), "{html}");
    assert!(html.contains("CNY 14800.00"), "{html}");
    assert!(html.contains("未还分期本金 CNY 1500.00"), "{html}");
}

#[tokio::test]
async fn dashboard_hides_completed_savings_and_shows_period_totals_with_bills_summary() {
    let app = TestApp::start().await;
    let cash = app.asset_account("CNY").await;
    app.force_balance(cash, "5000").await;

    // 新建一个未完成攒钱项目（目标 500，存 100）和一个已攒满项目（目标 200，存 200）。
    for (name, target, deposit) in [("进行中目标", "500", "100"), ("已攒完目标", "200", "200")]
    {
        assert_eq!(
            app.post(
                "/savings",
                &[
                    ("name", name.into()),
                    ("kind", "fund".into()),
                    ("target_amount", target.into()),
                    ("account_id", cash.to_string()),
                    ("note", String::new()),
                    ("auto_enabled", "false".into()),
                    ("amount", String::new()),
                    ("cycle", "month".into()),
                    ("next_run_at", String::new()),
                    ("end_at", String::new()),
                ],
            )
            .await
            .status(),
            StatusCode::SEE_OTHER
        );
        let project = app
            .scalar("SELECT MAX(id) AS value FROM savings_projects")
            .await;
        assert_eq!(
            app.post(
                "/savings/deposit",
                &[
                    ("project_id", project.to_string()),
                    ("amount", deposit.into())
                ]
            )
            .await
            .status(),
            StatusCode::SEE_OTHER
        );
    }

    // 今日记一笔收入 120、一笔支出 45。
    let now_str = (chrono::Utc::now() - chrono::Duration::minutes(2))
        .format("%Y-%m-%dT%H:%M")
        .to_string();
    assert_eq!(
        app.post(
            "/bills",
            &[
                ("account_id", cash.to_string()),
                ("kind", "income".into()),
                ("amount", "120".into()),
                ("category", "工资".into()),
                ("note", "今日收入".into()),
                ("happened_at", now_str.clone()),
            ],
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.post(
            "/bills",
            &[
                ("account_id", cash.to_string()),
                ("kind", "expense".into()),
                ("amount", "45".into()),
                ("category", "还款回归消费".into()),
                ("note", "今日支出".into()),
                ("happened_at", now_str),
            ],
        )
        .await
        .status(),
        StatusCode::OK
    );

    let dashboard = app.get("/dashboard").await.text().await.unwrap();
    assert!(dashboard.contains("进行中目标"), "{dashboard}");
    assert!(!dashboard.contains("已攒完目标"), "{dashboard}");
    // 攒满资金目标的 200 仍处于冻结状态，总冻结 300，余额 = 5000 + 120 - 45 = 5075，可用 = 4775。
    assert!(dashboard.contains("CNY 4775.00"), "{dashboard}");
    assert!(dashboard.contains("当年"), "{dashboard}");
    assert!(dashboard.contains("当月"), "{dashboard}");
    assert!(dashboard.contains("+CNY 120.00"), "{dashboard}");
    assert!(dashboard.contains("-CNY 45.00"), "{dashboard}");

    let bills_page = app.get("/bills").await.text().await.unwrap();
    assert!(bills_page.contains("本月收入"), "{bills_page}");
    assert!(bills_page.contains("本月支出"), "{bills_page}");
    assert!(bills_page.contains("本周"), "{bills_page}");
    assert!(bills_page.contains("本日"), "{bills_page}");
    assert!(bills_page.contains("本月恩格尔系数"), "{bills_page}");
    assert!(bills_page.contains("+CNY 120.00"), "{bills_page}");
    assert!(bills_page.contains("-CNY 45.00"), "{bills_page}");
    assert!(!bills_page.contains("本月截至今日统计"), "{bills_page}");
    assert!(
        !bills_page.contains("不随下方筛选或分页变化"),
        "{bills_page}"
    );
}

#[tokio::test]
async fn quick_entry_ranks_frequent_picks_adds_date_lock_and_removes_batch_ui() {
    let app = TestApp::start().await;
    let first_acc = app.asset_account("CNY").await;
    assert_eq!(
        app.post(
            "/accounts",
            &[
                ("name", "高频常用卡".into()),
                ("account_kind", "bank".into()),
                ("currency", "CNY".into()),
                ("card_number", "6222000000004321".into()),
                ("account_username", String::new()),
                ("credit_limit", "0".into()),
                ("billing_day", "1".into()),
                ("repayment_day", "20".into()),
                ("note", String::new()),
                ("transfer_fee_rate", "0".into()),
            ],
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let frequent_acc = app.scalar("SELECT MAX(id) AS value FROM accounts").await;
    app.force_balance(first_acc, "1000").await;
    app.force_balance(frequent_acc, "2000").await;

    assert_eq!(
        app.post(
            "/categories",
            &[("kind", "expense".into()), ("name", "高频咖啡".into())]
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        app.post(
            "/categories",
            &[
                ("kind", "expense".into()),
                ("name", "私密分类不该置顶".into())
            ]
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );

    let now_str = (chrono::Utc::now() - chrono::Duration::minutes(5))
        .format("%Y-%m-%dT%H:%M")
        .to_string();
    // 高频常用卡 + 高频咖啡 记 2 笔普通消费。
    for _ in 0..2 {
        assert_eq!(
            app.post(
                "/bills",
                &[
                    ("account_id", frequent_acc.to_string()),
                    ("kind", "expense".into()),
                    ("amount", "20".into()),
                    ("category", "高频咖啡".into()),
                    ("note", String::new()),
                    ("happened_at", now_str.clone()),
                ],
            )
            .await
            .status(),
            StatusCode::OK
        );
    }
    // 私密分类记 5 笔隐私账单：不应影响普通记一笔页面的常用排序。
    for _ in 0..5 {
        assert_eq!(
            app.post(
                "/bills",
                &[
                    ("account_id", first_acc.to_string()),
                    ("kind", "expense".into()),
                    ("amount", "10".into()),
                    ("category", "私密分类不该置顶".into()),
                    ("note", String::new()),
                    ("is_private", "true".into()),
                    ("happened_at", now_str.clone()),
                ],
            )
            .await
            .status(),
            StatusCode::OK
        );
    }

    let html = app.get("/bills/new").await.text().await.unwrap();
    assert!(
        html.contains("data-quick-chips-for=\"quick-bill-account\""),
        "{html}"
    );
    assert!(
        html.contains("data-quick-chips-for=\"quick-bill-category\""),
        "{html}"
    );
    assert!(html.contains("data-chip-other"), "{html}");
    assert!(html.contains("id=\"quick-time-lock\""), "{html}");
    assert!(html.contains("锁定日期"), "{html}");
    assert!(!html.contains("加入批量列表"), "{html}");
    assert!(!html.contains("quick-batch-panel"), "{html}");

    // 高频常用卡和高频咖啡应排在前面（早于 first_acc 和私密分类）。
    let acc_section = html
        .split("data-quick-chips-for=\"quick-bill-account\"")
        .nth(1)
        .unwrap();
    let frequent_acc_pos = acc_section.find("高频常用卡").unwrap();
    let first_acc_pos = acc_section.find("攒钱回归账户").unwrap();
    assert!(frequent_acc_pos < first_acc_pos);

    let cat_section = html
        .split("data-quick-chips-for=\"quick-bill-category\"")
        .nth(1)
        .unwrap()
        .split("</div>")
        .next()
        .unwrap();
    let frequent_cat_pos = cat_section.find("高频咖啡").unwrap();
    let default_cat_pos = cat_section.find("餐饮").unwrap();
    assert!(frequent_cat_pos < default_cat_pos);
    assert!(!cat_section.contains("私密分类不该置顶"));
}

#[tokio::test]
async fn aa_expense_offsets_multiple_linked_incomes_across_stats_and_preserves_balances() {
    let app = TestApp::start().await;
    let card = app.account("credit_card", "CNY").await;
    let cash_a = app.asset_account("CNY").await;
    let cash_b = app.asset_account("CNY").await;
    app.force_balance(cash_a, "1000").await;
    app.force_balance(cash_b, "500").await;

    // 开启月预算 150，用于验证 AA 抵消后只计自己那份 100（不超预算）。
    assert_eq!(
        app.post(
            "/budgets",
            &[
                ("daily_amount", String::new()),
                ("weekly_amount", String::new()),
                ("monthly_amount", "150".into()),
            ],
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );

    let now_str = (chrono::Utc::now() - chrono::Duration::minutes(5))
        .format("%Y-%m-%dT%H:%M")
        .to_string();

    // 先记一笔普通聚餐支出 300（信用卡，餐饮分类）和两笔普通历史收入（100 和 80，不同账户不同分类）。
    assert_eq!(
        app.post(
            "/bills",
            &[
                ("account_id", card.to_string()),
                ("kind", "expense".into()),
                ("amount", "300".into()),
                ("category", "餐饮".into()),
                ("note", "团队聚餐".into()),
                ("happened_at", now_str.clone()),
            ],
        )
        .await
        .status(),
        StatusCode::OK
    );
    let dinner_id = app.scalar("SELECT MAX(id) AS value FROM bills").await;

    assert_eq!(
        app.post(
            "/bills",
            &[
                ("account_id", cash_a.to_string()),
                ("kind", "income".into()),
                ("amount", "100".into()),
                ("category", "工资".into()),
                ("note", "张三AA".into()),
                ("happened_at", now_str.clone()),
            ],
        )
        .await
        .status(),
        StatusCode::OK
    );
    let inc1 = app.scalar("SELECT MAX(id) AS value FROM bills").await;

    assert_eq!(
        app.post(
            "/bills",
            &[
                ("account_id", cash_b.to_string()),
                ("kind", "income".into()),
                ("amount", "80".into()),
                ("category", "其他收入".into()),
                ("note", "李四AA".into()),
                ("happened_at", now_str.clone()),
            ],
        )
        .await
        .status(),
        StatusCode::OK
    );
    let inc2 = app.scalar("SELECT MAX(id) AS value FROM bills").await;

    // 再记一笔隐私收入 50，验证不能挂到普通 AA 支出下。
    assert_eq!(
        app.post(
            "/bills",
            &[
                ("account_id", cash_a.to_string()),
                ("kind", "income".into()),
                ("amount", "50".into()),
                ("category", "其他收入".into()),
                ("note", "隐私收入".into()),
                ("is_private", "true".into()),
                ("happened_at", now_str.clone()),
            ],
        )
        .await
        .status(),
        StatusCode::OK
    );
    let private_inc = app.scalar("SELECT MAX(id) AS value FROM bills").await;

    // 尝试把隐私收入挂到普通 AA 支出必须被拒绝。
    let cross_privacy = app
        .post(
            &format!("/bills/{dinner_id}/edit"),
            &[
                ("aa_form_present", "1".into()),
                ("account_id", card.to_string()),
                ("kind", "expense".into()),
                ("amount", "300".into()),
                ("category", "餐饮".into()),
                ("note", "团队聚餐".into()),
                ("happened_at", now_str.clone()),
                ("is_aa", "true".into()),
                ("aa_income_ids", private_inc.to_string()),
            ],
        )
        .await;
    assert_eq!(cross_privacy.status(), StatusCode::BAD_REQUEST);

    // 编辑历史支出，标注为 AA 支出并一次性挂钩 inc1 和 inc2 两笔历史收入。
    assert_eq!(
        app.post(
            &format!("/bills/{dinner_id}/edit"),
            &[
                ("aa_form_present", "1".into()),
                ("account_id", card.to_string()),
                ("kind", "expense".into()),
                ("amount", "300".into()),
                ("category", "餐饮".into()),
                ("note", "团队聚餐".into()),
                ("happened_at", now_str.clone()),
                ("is_aa", "true".into()),
                ("aa_income_ids", inc1.to_string()),
                ("aa_income_ids", inc2.to_string()),
            ],
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );

    // 再新建第 3 笔收入 20（使用任意自定义收入分类），直接在记一笔收入侧挂钩到 dinner_id（总 AA 收入 = 200，自付 = 100）。
    assert_eq!(
        app.post(
            "/categories",
            &[("kind", "income".into()), ("name", "人情往来".into())]
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        app.post(
            "/bills",
            &[
                ("account_id", cash_a.to_string()),
                ("kind", "income".into()),
                ("amount", "20".into()),
                ("category", "人情往来".into()),
                ("note", "王五AA".into()),
                ("happened_at", now_str.clone()),
                ("aa_of_bill_id", dinner_id.to_string()),
            ],
        )
        .await
        .status(),
        StatusCode::OK
    );
    let inc3 = app.scalar("SELECT MAX(id) AS value FROM bills").await;

    // 不能把已挂到 dinner_id 的 inc1 重复挂到另一笔 AA 支出下。
    let dup_link = app
        .post(
            "/bills",
            &[
                ("account_id", card.to_string()),
                ("kind", "expense".into()),
                ("amount", "120".into()),
                ("category", "餐饮".into()),
                ("note", "另一笔AA".into()),
                ("happened_at", now_str.clone()),
                ("is_aa", "true".into()),
                ("aa_income_ids", inc1.to_string()),
            ],
        )
        .await;
    assert_eq!(dup_link.status(), StatusCode::BAD_REQUEST);

    // 真实账户余额不受 AA 抵消影响：
    // card = -300, cash_a = 1000 + 100 + 50(隐私) + 20 = 1170, cash_b = 500 + 80 = 580
    assert_eq!(app.balance(card).await, "CNY -300.00");
    assert_eq!(app.balance(cash_a).await, "CNY 1170.00");
    assert_eq!(app.balance(cash_b).await, "CNY 580.00");

    // 仪表板：总收入仅含未关联的隐私收入 50，总支出只计自付部分 100，预算已用 100（剩余 50）。
    let dashboard = app.get("/dashboard").await.text().await.unwrap();
    assert!(dashboard.contains("+CNY 50.00"), "{dashboard}");
    assert!(dashboard.contains("-CNY 100.00"), "{dashboard}");
    assert!(dashboard.contains("CNY 100.00"), "{dashboard}");
    assert!(dashboard.contains("剩余 CNY 50.00"), "{dashboard}");

    // 账单页：本月支出 100，本月收入 50，明细正确标注 AA 原价划掉 + 自付价和 AA 抵消，并支持母账单 ↔ 子账单跳转与同组/仅看 AA 筛选。
    let bills_page = app.get("/bills").await.text().await.unwrap();
    assert!(
        bills_page.contains("<span>支出(抵扣)</span>"),
        "{bills_page}"
    );
    assert!(
        bills_page.contains(
            "line-through\">-CNY 300.00</span><span class=\"text-red-600\">-CNY 100.00</span>"
        ),
        "{bills_page}"
    );
    assert!(bills_page.contains("收入(抵扣)"), "{bills_page}");
    assert!(bills_page.contains("-CNY 100.00"), "{bills_page}");
    assert!(bills_page.contains("+CNY 50.00"), "{bills_page}");
    assert!(
        bills_page.contains(&format!("id=\"bill-{dinner_id}\"")),
        "{bills_page}"
    );
    assert!(
        bills_page.contains(&format!("id=\"bill-{inc1}\"")),
        "{bills_page}"
    );
    assert!(
        bills_page.contains(&format!(
            "href=\"#bill-{dinner_id}\" hx-boost=\"false\" title=\"团队聚餐 -CNY 300.00\""
        )),
        "{bills_page}"
    );
    assert!(bills_page.contains(">母账单</a>"), "{bills_page}");
    assert!(bills_page.contains(">子账单(3)</a>"), "{bills_page}");
    assert!(
        bills_page.contains(&format!("aa_group={dinner_id}")),
        "{bills_page}"
    );

    let aa_only_page = app.get("/bills?aa_only=true").await.text().await.unwrap();
    assert!(aa_only_page.contains("团队聚餐"), "{aa_only_page}");
    assert!(aa_only_page.contains("张三AA"), "{aa_only_page}");
    assert!(!aa_only_page.contains("强制设置余额"), "{aa_only_page}");

    let aa_group_page = app
        .get(&format!("/bills?aa_group={dinner_id}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(
        aa_group_page.contains("正在查看抵扣账单组"),
        "{aa_group_page}"
    );
    assert!(aa_group_page.contains("团队聚餐"), "{aa_group_page}");
    assert!(aa_group_page.contains("张三AA"), "{aa_group_page}");
    assert!(aa_group_page.contains("李四AA"), "{aa_group_page}");
    assert!(aa_group_page.contains("王五AA"), "{aa_group_page}");
    let paged_res = app
        .get("/bills?page=2&per_page=50&aa_only=&aa_group=")
        .await;
    assert_eq!(paged_res.status(), StatusCode::OK);
    assert!(!bills_page.contains("name=\"aa_group\" value=\"\""));

    // 统计页：同样只计自付支出 100 与净收入 50。
    let stats_page = app.get("/statistics").await.text().await.unwrap();
    assert!(stats_page.contains("CNY 100.00"), "{stats_page}");
    assert!(stats_page.contains("CNY 50.00"), "{stats_page}");

    // 删除 AA 支出时，关联的 3 笔收入不被删除，且自动解除挂钩恢复为普通收入。
    assert_eq!(
        app.post(&format!("/bills/{dinner_id}/delete"), &[])
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        app.scalar(&format!(
            "SELECT COUNT(*) AS value FROM bills WHERE id IN ({inc1}, {inc2}, {inc3}) AND aa_of_bill_id IS NULL"
        ))
        .await,
        3
    );
    // 解除后收入汇总恢复为 100 + 80 + 20 + 50 = 250，支出为 0。
    let dashboard_after = app.get("/dashboard").await.text().await.unwrap();
    assert!(dashboard_after.contains("+CNY 250.00"), "{dashboard_after}");
    assert!(dashboard_after.contains("-CNY 0.00"), "{dashboard_after}");
}
