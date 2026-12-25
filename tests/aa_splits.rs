use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine};
use reqwest::{header, Client, Response, StatusCode};
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};
use serde_json::{json, Value};
use std::{
    net::TcpListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

// 1x1 valid PNG
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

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
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "haruka-aa-splits-{}-{nonce}-{}",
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
                ("password", "aa-split-test-password"),
                ("confirm", "aa-split-test-password"),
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
                "/settings/time-lock",
                &[("entry_time_lock_days", "0".into())]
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

    async fn get_public(&self, path: &str) -> Response {
        self.client
            .get(format!("{}{path}", self.url))
            .send()
            .await
            .unwrap()
    }

    async fn post_public(&self, path: &str, fields: &[(&str, String)]) -> Response {
        self.client
            .post(format!("{}{path}", self.url))
            .form(fields)
            .send()
            .await
            .unwrap()
    }

    async fn scalar(&self, sql: &str) -> i64 {
        self.db
            .query_one(Statement::from_string(DbBackend::Sqlite, sql.to_string()))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "value")
            .unwrap()
    }

    async fn scalar_text(&self, sql: &str) -> String {
        self.db
            .query_one(Statement::from_string(DbBackend::Sqlite, sql.to_string()))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "value")
            .unwrap()
    }

    async fn balance(&self, id: i64) -> String {
        let res = self.get(&format!("/accounts/{id}/balance-summary")).await;
        assert_eq!(res.status(), StatusCode::OK);
        res.json::<Value>().await.unwrap()["balance"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn create_account(&self, name: &str, kind: &str, balance: &str) -> i64 {
        let res = self
            .post(
                "/accounts",
                &[
                    ("name", name.into()),
                    ("account_kind", kind.into()),
                    ("currency", "CNY".into()),
                    ("card_number", String::new()),
                    ("account_username", String::new()),
                    ("credit_limit", "0".into()),
                    ("billing_day", "1".into()),
                    ("repayment_day", "20".into()),
                    ("note", String::new()),
                    ("transfer_fee_rate", "0".into()),
                ],
            )
            .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let id = self.scalar("SELECT MAX(id) AS value FROM accounts").await;
        if balance != "0" {
            let set_res = self
                .post(
                    &format!("/accounts/{id}/balance"),
                    &[("balance", balance.into())],
                )
                .await;
            assert_eq!(set_res.status(), StatusCode::SEE_OTHER);
        }
        id
    }

    async fn create_expense(&self, account_id: i64, amount: &str, note: &str) -> i64 {
        let res = self
            .post(
                "/bills",
                &[
                    ("account_id", account_id.to_string()),
                    ("kind", "expense".into()),
                    ("amount", amount.into()),
                    ("category", "餐饮".into()),
                    ("note", note.into()),
                    ("happened_at", "2026-10-15T12:00".into()),
                ],
            )
            .await;
        assert_eq!(res.status(), StatusCode::OK);
        self.scalar("SELECT MAX(id) AS value FROM bills").await
    }
}

impl Drop for TestApp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn extract_attr_value(html: &str, marker: &str) -> String {
    let start = html.find(marker).expect("marker not found") + marker.len();
    let rest = &html[start..];
    let end = rest.find('"').expect("closing quote not found");
    rest[..end].to_string()
}

#[tokio::test]
async fn aa_payment_methods_and_open_split_claim_and_confirm_flow() {
    let app = TestApp::start().await;
    let wechat = app.create_account("微信", "payment", "1000").await;
    let bank = app.create_account("招行卡", "bank", "2000").await;
    let income_cat_id = app
        .scalar("SELECT id AS value FROM categories WHERE kind = 'income' ORDER BY id LIMIT 1")
        .await;

    // 1. 拒绝非法非图片收款码（例如 SVG）
    let fake_svg = format!(
        "data:image/png;base64,{}",
        BASE64_STANDARD.encode(b"<svg xmlns='http://www.w3.org/2000/svg'></svg>")
    );
    let bad_res = app
        .post(
            "/aa/payment-methods",
            &[("name", "假图片".into()), ("qr_data_url", fake_svg)],
        )
        .await;
    assert_eq!(bad_res.status(), StatusCode::BAD_REQUEST);

    // 2. 上传微信收款码 & 微信商家码（都绑定到同一个「微信」账户），再加一个纯文本 FPS
    let qr_data_url = format!("data:image/png;base64,{}", BASE64_STANDARD.encode(TINY_PNG));
    for name in ["微信", "微信商家"] {
        let res = app
            .post(
                "/aa/payment-methods",
                &[
                    ("name", name.into()),
                    ("qr_data_url", qr_data_url.clone()),
                    ("default_account_id", wechat.to_string()),
                    ("is_default", "true".into()),
                ],
            )
            .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
    }
    let pm_wechat_id = app
        .scalar("SELECT MIN(id) AS value FROM aa_payment_methods")
        .await;
    let res_fps = app
        .post(
            "/aa/payment-methods",
            &[
                ("name", "FPS".into()),
                ("detail_text", "FPS ID: 88990011\n姓名: 测试用户".into()),
                ("default_account_id", bank.to_string()),
                ("is_default", "true".into()),
            ],
        )
        .await;
    assert_eq!(res_fps.status(), StatusCode::SEE_OTHER);
    let pm_fps_id = app
        .scalar("SELECT MAX(id) AS value FROM aa_payment_methods")
        .await;

    // 数据库中图片和文字均为密文
    let stored_detail = app
        .scalar_text(&format!(
            "SELECT detail_text AS value FROM aa_payment_methods WHERE id = {pm_fps_id}"
        ))
        .await;
    assert!(!stored_detail.contains("88990011"));

    // 已解锁读取收款码预览
    let qr_res = app
        .get(&format!("/aa/payment-methods/{pm_wechat_id}/qr"))
        .await;
    assert_eq!(qr_res.status(), StatusCode::OK);
    assert_eq!(qr_res.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(qr_res.headers()[header::CACHE_CONTROL], "no-store");

    // 3. 创建两笔支出（火锅 240 + 打车 42），不手动勾 AA，验证建单自动标 AA
    let hotpot_id = app.create_expense(bank, "240", "周五火锅").await;
    let taxi_id = app.create_expense(bank, "42", "饭后打车").await;

    // 新建免密快捷 AA 结算单：
    // 火锅 240（我、蛋蛋、张三 3 人均摊各 80）
    // 打车 42（蛋蛋、张三 2 人均摊各 21）
    // 手工外币拉面 JPY 2000 折算 CNY 100，优惠 -10 → CNY 90（我、蛋蛋 2 人均摊各 45）
    // 汇总：我 125.00，蛋蛋 146.00，张三 101.00
    let payload = json!({
        "title": "周五聚餐 AA",
        "settle_currency": "CNY",
        "note": "平摊小单，选自己名字付款",
        "require_password": false,
        "payment_method_ids": [pm_wechat_id, pm_fps_id],
        "participants": [
            {"key": "self", "name": "我", "is_self": true, "password": ""},
            {"key": "p1", "name": "蛋蛋", "is_self": false, "password": ""},
            {"key": "p2", "name": "张三", "is_self": false, "password": ""}
        ],
        "items": [
            {
                "key": "i1",
                "bill_id": hotpot_id,
                "title": "周五火锅",
                "original_currency": "CNY",
                "original_cents": 24000,
                "settled_cents": 24000,
                "fx_note": "",
                "adjustment_cents": 0,
                "split_mode": "equal",
                "participant_keys": ["self", "p1", "p2"],
                "custom_amounts": {}
            },
            {
                "key": "i2",
                "bill_id": taxi_id,
                "title": "饭后打车",
                "original_currency": "CNY",
                "original_cents": 4200,
                "settled_cents": 4200,
                "fx_note": "",
                "adjustment_cents": 0,
                "split_mode": "equal",
                "participant_keys": ["p1", "p2"],
                "custom_amounts": {}
            },
            {
                "key": "i3",
                "bill_id": null,
                "title": "外币拉面",
                "original_currency": "JPY",
                "original_cents": 200000,
                "settled_cents": 10000,
                "fx_note": "按信用卡实付折算",
                "adjustment_cents": -1000,
                "split_mode": "equal",
                "participant_keys": ["self", "p1"],
                "custom_amounts": {}
            }
        ]
    });

    let create_res = app
        .post(
            "/aa",
            &[
                ("payload_json", payload.to_string()),
                ("share_enabled", "true".into()),
                ("expires_at", "2027-12-31T23:59".into()),
            ],
        )
        .await;
    assert_eq!(create_res.status(), StatusCode::SEE_OTHER);
    let split_id = app.scalar("SELECT MAX(id) AS value FROM aa_splits").await;

    // 关联的 2 笔原支出应自动被标为 is_aa = 1
    assert_eq!(
        app.scalar(&format!(
            "SELECT is_aa AS value FROM bills WHERE id = {hotpot_id}"
        ))
        .await,
        1
    );
    assert_eq!(
        app.scalar(&format!(
            "SELECT is_aa AS value FROM bills WHERE id = {taxi_id}"
        ))
        .await,
        1
    );

    let detail_html = app
        .get(&format!("/aa/{split_id}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(detail_html.contains("CNY 146.00"), "{detail_html}");
    assert!(detail_html.contains("CNY 101.00"), "{detail_html}");
    let share_path = extract_attr_value(&detail_html, "data-share-path=\"");
    assert!(share_path.starts_with("/aa/s/"));

    // 4. 未登录打开公开免密收款页：安全头正确，列出点选名单、收款码和纯文本
    let pub_res = app.get_public(&share_path).await;
    assert_eq!(pub_res.status(), StatusCode::OK);
    assert_eq!(pub_res.headers()[header::CACHE_CONTROL], "no-store");
    assert!(pub_res.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("img-src 'self' data:"));
    let pub_html = pub_res.text().await.unwrap();
    assert!(pub_html.contains("蛋蛋"));
    assert!(pub_html.contains("CNY 146.00"));
    assert!(pub_html.contains("张三"));
    assert!(pub_html.contains("CNY 101.00"));
    assert!(pub_html.contains("data:image/png;base64,"));
    assert!(pub_html.contains("FPS ID: 88990011"));
    // 多支付方式时显示选择按钮且默认折叠面板，不全部平铺；三步分页容器存在
    assert!(pub_html.contains("data-step=\"1\""));
    assert!(pub_html.contains("data-step=\"2\""));
    assert!(pub_html.contains("data-step=\"3\""));
    assert!(pub_html.contains("data-pick-pm=\"0\""));
    assert!(pub_html.contains("data-pm-panel=\"0\" hidden"));

    // AA 详情页二维码端点返回本地离线 SVG 且禁止缓存
    let qr_svg_res = app
        .get(&format!(
            "/aa/{split_id}/qr.svg?origin=https://haruka.example.com"
        ))
        .await;
    assert_eq!(qr_svg_res.status(), StatusCode::OK);
    assert_eq!(
        qr_svg_res.headers()[header::CONTENT_TYPE],
        "image/svg+xml; charset=utf-8"
    );
    assert_eq!(qr_svg_res.headers()[header::CACHE_CONTROL], "no-store");
    let qr_svg = qr_svg_res.text().await.unwrap();
    assert!(qr_svg.starts_with("<svg ") && qr_svg.contains("fill=\"#000000\""));

    // 张三点「我已付款」（带所选支付方式）—— 绝不能自动改变余额或写入账单！
    let claim_res = app
        .post_public(
            &format!("{share_path}/claim"),
            &[
                ("participant_key", "p2".into()),
                ("payment_method", "微信".into()),
                ("claim_note", "尾号 101".into()),
            ],
        )
        .await;
    assert_eq!(claim_res.status(), StatusCode::SEE_OTHER);
    assert_eq!(app.balance(wechat).await, "CNY 1000.00");

    // 账主详情页看到张三「待核实」及解密后的支付方式和备注
    let detail_after_claim = app
        .get(&format!("/aa/{split_id}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(detail_after_claim.contains("对方已标记付款 · 待核实"));
    assert!(detail_after_claim.contains("支付方式：微信 · 尾号 101"));

    // 5. 账主确认张三实收 CNY 101.00 入微信账户（默认按比例拆分挂钩火锅 80 + 打车 21）
    let confirm_res = app
        .post(
            &format!("/aa/{split_id}/confirm"),
            &[
                ("participant_key", "p2".into()),
                ("actual_amount", "101.00".into()),
                ("account_id", wechat.to_string()),
                ("category_id", income_cat_id.to_string()),
                ("happened_at", "2026-10-15T18:00".into()),
                ("note", "AA收款 · 张三".into()),
                ("allocation_mode", "split".into()),
            ],
        )
        .await;
    assert_eq!(confirm_res.status(), StatusCode::SEE_OTHER);

    // 微信余额 +101.00，且分别生成 2 笔挂钩收入账单（+80 挂火锅，+21 挂打车）
    assert_eq!(app.balance(wechat).await, "CNY 1101.00");
    assert_eq!(
        app.scalar(&format!(
            "SELECT COUNT(*) AS value FROM bills WHERE aa_of_bill_id = {hotpot_id}"
        ))
        .await,
        1
    );
    assert_eq!(
        app.scalar(&format!(
            "SELECT COUNT(*) AS value FROM bills WHERE aa_of_bill_id = {taxi_id}"
        ))
        .await,
        1
    );

    // 账单页火锅自付额从 240 抵消为 160，打车从 42 抵消为 21；备注具备两行省略与详情入口
    let bills_html = app.get("/bills").await.text().await.unwrap();
    assert!(bills_html.contains("-CNY 160.00"), "{bills_html}");
    assert!(bills_html.contains("-CNY 21.00"), "{bills_html}");
    assert!(bills_html.contains("data-note-cell"));
    assert!(bills_html.contains(&format!("/bills/{hotpot_id}")));

    // 账单详情页展示完整备注、AA 抵消自付、关联 AA 结算单与关联 AA 收款
    let bill_detail_html = app
        .get(&format!("/bills/{hotpot_id}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(bill_detail_html.contains("周五火锅"), "{bill_detail_html}");
    assert!(
        bill_detail_html.contains("-CNY 160.00"),
        "{bill_detail_html}"
    );
    assert!(
        bill_detail_html.contains(&format!("/aa/{split_id}")),
        "{bill_detail_html}"
    );
    assert!(
        bill_detail_html.contains("AA收款 · 张三"),
        "{bill_detail_html}"
    );

    // 跨账户 AA 冲抵：招行卡支出 240 + 42 = 282，张三转入微信 101，招行卡详情页累计支出应冲抵为 181.00
    let bank_html = app
        .get(&format!("/accounts/{bank}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(bank_html.contains("CNY 181.00"), "{bank_html}");
    // 微信详情页累计收入不包含 AA 抵消收入（仍为 0.00）
    let wechat_html = app
        .get(&format!("/accounts/{wechat}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(wechat_html.contains("+CNY 0.00"), "{wechat_html}");
}

#[tokio::test]
async fn aa_password_mode_isolates_participants_and_privacy_revokes_shares() {
    let app = TestApp::start().await;
    let bank = app.create_account("储蓄卡", "bank", "2000").await;
    let b1 = app.create_expense(bank, "100", "机票").await;
    let b2 = app.create_expense(bank, "50", "门票").await;

    // 1. 按人密码模式 AA 结算单
    let payload = json!({
        "title": "旅行私密分摊",
        "settle_currency": "CNY",
        "note": "输入各自密码查看",
        "require_password": true,
        "payment_method_ids": [],
        "participants": [
            {"key": "self", "name": "我", "is_self": true, "password": ""},
            {"key": "p1", "name": "小红", "is_self": false, "password": "RED111"},
            {"key": "p2", "name": "小明", "is_self": false, "password": "BLU222"}
        ],
        "items": [
            {
                "key": "i1",
                "bill_id": b1,
                "title": "机票",
                "original_currency": "CNY",
                "original_cents": 10000,
                "settled_cents": 10000,
                "fx_note": "",
                "adjustment_cents": 0,
                "split_mode": "equal",
                "participant_keys": ["self", "p1"],
                "custom_amounts": {}
            },
            {
                "key": "i2",
                "bill_id": b2,
                "title": "门票",
                "original_currency": "CNY",
                "original_cents": 5000,
                "settled_cents": 5000,
                "fx_note": "",
                "adjustment_cents": 0,
                "split_mode": "equal",
                "participant_keys": ["self", "p2"],
                "custom_amounts": {}
            }
        ]
    });
    let res = app
        .post(
            "/aa",
            &[
                ("payload_json", payload.to_string()),
                ("share_enabled", "true".into()),
                ("expires_at", "2027-12-31T23:59".into()),
            ],
        )
        .await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let split_id = app.scalar("SELECT MAX(id) AS value FROM aa_splits").await;
    let detail_html = app
        .get(&format!("/aa/{split_id}"))
        .await
        .text()
        .await
        .unwrap();
    let share_path = extract_attr_value(&detail_html, "data-share-path=\"");

    // GET 公开页绝不泄露任何人名或金额
    let locked_html = app.get_public(&share_path).await.text().await.unwrap();
    assert!(locked_html.contains("旅行私密分摊"));
    assert!(!locked_html.contains("小红"));
    assert!(!locked_html.contains("小明"));
    assert!(!locked_html.contains("CNY 50.00"));

    // 错密码提示失败
    let wrong_html = app
        .post_public(&share_path, &[("password", "WRONG".into())])
        .await
        .text()
        .await
        .unwrap();
    assert!(wrong_html.contains("密码不正确"));

    // 输入小红密码：只看小红的 50.00 和机票，看不到小明和门票
    let red_html = app
        .post_public(&share_path, &[("password", "RED111".into())])
        .await
        .text()
        .await
        .unwrap();
    assert!(red_html.contains("小红"));
    assert!(red_html.contains("机票"));
    assert!(red_html.contains("CNY 50.00"));
    assert!(!red_html.contains("小明"));
    assert!(!red_html.contains("门票"));

    // 用小红密码试图替小明 claim 必须被拒（不可用页）
    let cross_claim = app
        .post_public(
            &format!("{share_path}/claim"),
            &[
                ("participant_key", "p2".into()),
                ("password", "RED111".into()),
            ],
        )
        .await
        .text()
        .await
        .unwrap();
    assert!(cross_claim.contains("链接不可用") || !cross_claim.contains("小明"));

    // 2. 多选打包分享 /bills/share-bundle
    let bundle_res = app
        .post(
            "/bills/share-bundle",
            &[
                ("bill_ids", format!("{b1},{b2}")),
                ("title", "旅行双账单".into()),
                ("expires_at", "2027-12-31T23:59".into()),
            ],
        )
        .await;
    assert_eq!(bundle_res.status(), StatusCode::SEE_OTHER);
    let loc = bundle_res.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string();
    let bundle_form_html = app.get(&loc).await.text().await.unwrap();
    let bundle_share_path = extract_attr_value(&bundle_form_html, "data-share-path=\"");
    let bundle_public = app
        .get_public(&bundle_share_path)
        .await
        .text()
        .await
        .unwrap();
    assert!(bundle_public.contains("旅行双账单"));
    assert!(bundle_public.contains("机票"));
    assert!(bundle_public.contains("门票"));

    // 3. 开启隐私密码并把 b1 转成隐私账单 -> 自动撤销关联的 AA 公开链接和打包分享！
    assert_eq!(
        app.post(
            "/privacy/setup",
            &[
                ("password", "privacy-pass-123".into()),
                ("confirm", "privacy-pass-123".into()),
            ],
        )
        .await
        .status(),
        StatusCode::OK
    );
    let edit_priv = app
        .post(
            &format!("/bills/{b1}/edit"),
            &[
                ("account_id", bank.to_string()),
                ("kind", "expense".into()),
                ("amount", "100".into()),
                ("category", "餐饮".into()),
                ("note", "机票".into()),
                ("happened_at", "2026-10-15T12:00".into()),
                ("is_private", "true".into()),
            ],
        )
        .await;
    assert_eq!(edit_priv.status(), StatusCode::SEE_OTHER);

    // 两个公开链接均应失效
    let revoked_aa = app.get_public(&share_path).await.text().await.unwrap();
    assert!(!revoked_aa.contains("旅行私密分摊"));
    let revoked_bundle = app
        .get_public(&bundle_share_path)
        .await
        .text()
        .await
        .unwrap();
    assert!(!revoked_bundle.contains("旅行双账单"));
}

#[tokio::test]
async fn partially_refunded_expense_can_be_set_as_aa_and_transfer_time_can_be_edited() {
    let app = TestApp::start().await;
    let wechat = app.create_account("微信", "payment", "1000").await;
    let bank = app.create_account("招行卡", "bank", "2000").await;

    // 1. 创建一笔 CNY 100 的支出，并部分退款 CNY 20（剩余净消费 CNY 80）
    let dinner_id = app.create_expense(bank, "100", "聚餐原单").await;
    let refund_res = app
        .post(
            &format!("/bills/{dinner_id}/refund"),
            &[
                ("mode", "partial".into()),
                ("amount", "20".into()),
                ("happened_at", "2026-10-15T13:00".into()),
                ("note", "退一道菜".into()),
            ],
        )
        .await;
    assert_eq!(refund_res.status(), StatusCode::OK);

    // 记一笔朋友转来的 CNY 40 收入
    let inc_res = app
        .post(
            "/bills",
            &[
                ("account_id", wechat.to_string()),
                ("kind", "income".into()),
                ("amount", "40".into()),
                ("category", "其他收入".into()),
                ("note", "朋友转回".into()),
                ("happened_at", "2026-10-15T14:00".into()),
            ],
        )
        .await;
    assert_eq!(inc_res.status(), StatusCode::OK);
    let inc_id = app.scalar("SELECT MAX(id) AS value FROM bills").await;

    // 部分退款账单应允许打开编辑页，且篡改金额必须被拒
    let edit_page = app.get(&format!("/bills/{dinner_id}/edit")).await;
    assert_eq!(edit_page.status(), StatusCode::OK);
    let edit_html = edit_page.text().await.unwrap();
    assert!(edit_html.contains("部分退款账单仅可修改分类、备注与抵扣关联"));

    let tamper_res = app
        .post(
            &format!("/bills/{dinner_id}/edit"),
            &[
                ("amount", "50".into()),
                ("category", "餐饮".into()),
                ("note", "篡改".into()),
            ],
        )
        .await;
    assert_eq!(tamper_res.status(), StatusCode::BAD_REQUEST);

    // 合法编辑：设为 AA 母账单并挂钩 inc_id（净消费从 80 抵消为 40）
    let ok_edit = app
        .post(
            &format!("/bills/{dinner_id}/edit"),
            &[
                ("aa_form_present", "1".into()),
                ("category", "餐饮".into()),
                ("note", "聚餐部分退款后AA".into()),
                ("is_aa", "true".into()),
                ("aa_income_ids", inc_id.to_string()),
            ],
        )
        .await;
    assert_eq!(ok_edit.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        app.scalar(&format!(
            "SELECT is_aa AS value FROM bills WHERE id = {dinner_id}"
        ))
        .await,
        1
    );
    assert_eq!(
        app.scalar(&format!(
            "SELECT COALESCE(aa_of_bill_id, 0) AS value FROM bills WHERE id = {inc_id}"
        ))
        .await,
        dinner_id
    );
    // 账单页显示 支出(抵扣、部分退款) 且自付额为 -CNY 40.00
    let bills_html = app.get("/bills").await.text().await.unwrap();
    assert!(bills_html.contains("支出(抵扣、部分退款)"), "{bills_html}");
    assert!(bills_html.contains("-CNY 40.00"), "{bills_html}");

    // 再挂一笔 65.50 的抵扣收入（共 2 笔收入子账单：40 + 65.50 = 105.50），
    // 使 1 对多抵扣后净扣费 < 0.00（100 - 20退款 - 105.50 = -25.50）：
    // 母账单直接显示绿色 +CNY 25.50（不藏在悬停里），且统计真实计入总收入 +CNY 25.50、总支出 -CNY 0.00！
    let over_inc_res = app
        .post(
            "/bills",
            &[
                ("account_id", bank.to_string()),
                ("kind", "income".into()),
                ("amount", "65.50".into()),
                ("category", "工资".into()),
                ("note", "超额抵扣收入".into()),
                ("happened_at", "2026-10-16T15:00".into()),
                ("aa_of_bill_id", dinner_id.to_string()),
            ],
        )
        .await;
    assert_eq!(over_inc_res.status(), StatusCode::OK);
    let bills_over_html = app.get("/bills").await.text().await.unwrap();
    assert!(
        bills_over_html.contains(
            "line-through\">-CNY 100.00</span><span class=\"text-green-600\">+CNY 25.50</span>"
        ),
        "{bills_over_html}"
    );
    let detail_over_html = app
        .get(&format!("/bills/{dinner_id}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(
        detail_over_html.contains("text-green-600\">+CNY 25.50</div>"),
        "{detail_over_html}"
    );
    assert!(
        detail_over_html.contains("抵扣后净收入"),
        "{detail_over_html}"
    );
    let stats_over_html = app
        .get("/statistics?start_date=2026-10-01&end_date=2026-10-31")
        .await
        .text()
        .await
        .unwrap();
    assert!(stats_over_html.contains("+CNY 25.50"), "{stats_over_html}");
    assert!(stats_over_html.contains("-CNY 0.00"), "{stats_over_html}");

    // 2. 创建一笔带手续费的转账，验证可以修改时间并同步手续费账单时间，未来时间被拒
    let tr_res = app
        .post(
            "/transfers",
            &[
                ("from_account_id", bank.to_string()),
                ("to_account_id", wechat.to_string()),
                ("amount", "100".into()),
                ("fee_amount", "1".into()),
                ("note", "测试转账".into()),
                ("happened_at", "2026-10-15T10:00".into()),
            ],
        )
        .await;
    assert_eq!(tr_res.status(), StatusCode::OK);
    let tr_id = app.scalar("SELECT MAX(id) AS value FROM transfers").await;
    let fee_bill_id = app
        .scalar(&format!(
            "SELECT COALESCE(fee_bill_id, 0) AS value FROM transfers WHERE id = {tr_id}"
        ))
        .await;
    assert!(fee_bill_id > 0);

    let tr_edit_page = app.get(&format!("/transfers/{tr_id}/edit")).await;
    assert_eq!(tr_edit_page.status(), StatusCode::OK);

    // 未来时间拒绝
    let future_res = app
        .post(
            &format!("/transfers/{tr_id}/edit"),
            &[("happened_at", "2099-01-01T00:00".into())],
        )
        .await;
    assert_eq!(future_res.status(), StatusCode::BAD_REQUEST);

    // 正常修改为 2026-10-14T08:30，同时手续费账单时间同步更新
    let update_tr = app
        .post(
            &format!("/transfers/{tr_id}/edit"),
            &[("happened_at", "2026-10-14T08:30".into())],
        )
        .await;
    assert_eq!(update_tr.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        app.scalar_text(&format!(
            "SELECT strftime('%Y-%m-%dT%H:%M', happened_at) AS value FROM transfers WHERE id = {tr_id}"
        ))
        .await,
        "2026-10-14T08:30"
    );
    assert_eq!(
        app.scalar_text(&format!(
            "SELECT strftime('%Y-%m-%dT%H:%M', happened_at) AS value FROM bills WHERE id = {fee_bill_id}"
        ))
        .await,
        "2026-10-14T08:30"
    );
}

#[tokio::test]
async fn checkout_assistant_handles_dishes_coupons_manual_totals_and_atomic_billing() {
    let app = TestApp::start().await;
    let wechat = app.create_account("微信", "payment", "1000").await;
    let bank = app.create_account("招行卡", "bank", "2000").await;
    let expense_cat_id = app
        .scalar("SELECT id AS value FROM categories WHERE kind = 'expense' ORDER BY id LIMIT 1")
        .await;
    let income_cat_id = app
        .scalar("SELECT id AS value FROM categories WHERE kind = 'income' ORDER BY id LIMIT 1")
        .await;

    // 1. 买单助手：3 道小菜（锅底 120 三人AA、毛肚 120 三人AA、冰可乐 60 张三独享）= 原价 300.00
    //    用券：2 张「美团 79 抵 100」（买券实付 158.00 抵 200.00，门店尾款 100.00，实付总计 258.00，净省 42.00）
    //    按原价占比（我 80 / 蛋蛋 80 / 张三 140）：
    //      蛋蛋 = round(25800 * 8000 / 30000) = 6880 (68.80)
    //      张三 = round(25800 * 14000 / 30000) = 12040 (120.40)
    //      我   = 25800 - 6880 - 12040 = 6880 (68.80)
    let payload = json!({
        "title": "海底捞买单",
        "settle_currency": "CNY",
        "note": "用券实付折算",
        "require_password": false,
        "payment_method_ids": [],
        "participants": [
            {"key": "self", "name": "我", "is_self": true, "password": ""},
            {"key": "p1", "name": "蛋蛋", "is_self": false, "password": ""},
            {"key": "p2", "name": "张三", "is_self": false, "password": ""}
        ],
        "items": [
            {
                "key": "i1",
                "bill_id": null,
                "title": "锅底",
                "original_currency": "CNY",
                "original_cents": 12000,
                "settled_cents": 12000,
                "fx_note": "",
                "adjustment_cents": 0,
                "split_mode": "equal",
                "participant_keys": ["self", "p1", "p2"],
                "custom_amounts": {}
            },
            {
                "key": "i2",
                "bill_id": null,
                "title": "毛肚",
                "original_currency": "CNY",
                "original_cents": 12000,
                "settled_cents": 12000,
                "fx_note": "",
                "adjustment_cents": 0,
                "split_mode": "equal",
                "participant_keys": ["self", "p1", "p2"],
                "custom_amounts": {}
            },
            {
                "key": "i3",
                "bill_id": null,
                "title": "冰可乐",
                "original_currency": "CNY",
                "original_cents": 6000,
                "settled_cents": 6000,
                "fx_note": "",
                "adjustment_cents": 0,
                "split_mode": "equal",
                "participant_keys": ["p2"],
                "custom_amounts": {}
            }
        ],
        "coupons": [
            {"name": "美团代金券", "cost_cents": 7900, "value_cents": 10000, "count": 2}
        ],
        "manual_totals_enabled": false,
        "manual_totals": {}
    });

    // 打开买单助手页面
    let form_res = app.get("/aa/checkout").await;
    assert_eq!(form_res.status(), StatusCode::OK);

    // 买券 158 扣微信，门店尾款 100 扣招行卡，自动扣款并生成 AA 结算单
    let checkout_res = app
        .post(
            "/aa/checkout",
            &[
                ("payload_json", payload.to_string()),
                ("share_enabled", "true".into()),
                ("expires_at", "2027-12-31T23:59".into()),
                ("pay_mode", "split_coupon".into()),
                ("coupon_pay_mode", "new".into()),
                ("coupon_account_id", wechat.to_string()),
                ("store_account_id", bank.to_string()),
                ("category_id", expense_cat_id.to_string()),
                ("happened_at", "2026-10-16T19:30".into()),
            ],
        )
        .await;
    assert_eq!(checkout_res.status(), StatusCode::SEE_OTHER);

    // 扣款余额精准变化：微信 1000 - 158 = 842.00，招行卡 2000 - 100 = 1900.00
    assert_eq!(app.balance(wechat).await, "CNY 842.00");
    assert_eq!(app.balance(bank).await, "CNY 1900.00");
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM bills WHERE kind = 'expense' AND is_aa = 1")
            .await,
        2
    );

    let split_id = app.scalar("SELECT MAX(id) AS value FROM aa_splits").await;
    let detail_html = app
        .get(&format!("/aa/{split_id}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(detail_html.contains("CNY 258.00"), "{detail_html}");
    assert!(detail_html.contains("CNY 300.00"), "{detail_html}");
    assert!(detail_html.contains("净省 CNY 42.00"), "{detail_html}");
    assert!(detail_html.contains("CNY 68.80"), "{detail_html}");
    assert!(detail_html.contains("CNY 120.40"), "{detail_html}");
    assert!(detail_html.contains("张三 独享"), "{detail_html}");

    let share_path = extract_attr_value(&detail_html, "data-share-path=\"");
    let pub_html = app.get_public(&share_path).await.text().await.unwrap();
    assert!(pub_html.contains("净省 CNY 42.00"), "{pub_html}");
    assert!(pub_html.contains("CNY 120.40"), "{pub_html}");
    assert!(pub_html.contains("张三 独享"), "{pub_html}");

    // 确认张三实付 120.40 入微信：自动按 158:100 拆分成 2 笔挂钩收入冲抵买券支出与门店尾款
    let confirm_res = app
        .post(
            &format!("/aa/{split_id}/confirm"),
            &[
                ("participant_key", "p2".into()),
                ("actual_amount", "120.40".into()),
                ("account_id", wechat.to_string()),
                ("category_id", income_cat_id.to_string()),
                ("happened_at", "2026-10-16T20:00".into()),
                ("allocation_mode", "split".into()),
            ],
        )
        .await;
    assert_eq!(confirm_res.status(), StatusCode::SEE_OTHER);
    assert_eq!(app.balance(wechat).await, "CNY 962.40");
    assert_eq!(
        app.scalar("SELECT COUNT(*) AS value FROM bills WHERE kind = 'income' AND aa_of_bill_id IS NOT NULL")
            .await,
        2
    );

    // 2. 手动填写每人总应付：总和不等于实付总额（258）必须拒绝，等于 258 则通过并正确展示
    let mut bad_manual = payload.clone();
    bad_manual["manual_totals_enabled"] = json!(true);
    bad_manual["manual_totals"] = json!({"self": 10000, "p1": 8000, "p2": 7000}); // sum=250 != 258
    let bad_res = app
        .post(
            "/aa/checkout",
            &[
                ("payload_json", bad_manual.to_string()),
                ("pay_mode", "none".into()),
            ],
        )
        .await;
    assert_eq!(bad_res.status(), StatusCode::BAD_REQUEST);

    let mut ok_manual = payload;
    ok_manual["title"] = json!("手动应付测试");
    ok_manual["manual_totals_enabled"] = json!(true);
    ok_manual["manual_totals"] = json!({"self": 10800, "p1": 7500, "p2": 7500}); // sum=258
    let ok_res = app
        .post(
            "/aa/checkout",
            &[
                ("payload_json", ok_manual.to_string()),
                ("share_enabled", "true".into()),
                ("pay_mode", "single".into()),
                ("pay_account_id", bank.to_string()),
                ("category_id", expense_cat_id.to_string()),
                ("happened_at", "2026-10-16T21:00".into()),
            ],
        )
        .await;
    assert_eq!(ok_res.status(), StatusCode::SEE_OTHER);
    // 招行卡再扣 258.00 -> 1900 - 258 = 1642.00
    assert_eq!(app.balance(bank).await, "CNY 1642.00");
    let manual_split_id = app.scalar("SELECT MAX(id) AS value FROM aa_splits").await;
    let manual_detail = app
        .get(&format!("/aa/{manual_split_id}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(manual_detail.contains("CNY 108.00"), "{manual_detail}");
    assert!(manual_detail.contains("CNY 75.00"), "{manual_detail}");
    assert!(
        manual_detail.contains("已启用手动指定每人总应付金额"),
        "{manual_detail}"
    );
}

#[tokio::test]
async fn bidirectional_offset_income_parent_partial_refund_installment_and_auto_refund_grouping() {
    let app = TestApp::start().await;
    let wechat = app.create_account("微信", "payment", "1000").await;
    let bank = app.create_account("储蓄卡", "bank", "1000").await;
    // 创建一个带授信额度的信用卡以测试分期消费作为抵扣子账单
    let card_res = app
        .post(
            "/accounts",
            &[
                ("name", "招行信用卡".into()),
                ("account_kind", "credit_card".into()),
                ("currency", "CNY".into()),
                ("card_number", String::new()),
                ("account_username", String::new()),
                ("credit_limit", "5000".into()),
                ("billing_day", "10".into()),
                ("repayment_day", "25".into()),
                ("note", String::new()),
                ("transfer_fee_rate", "0".into()),
            ],
        )
        .await;
    assert_eq!(card_res.status(), StatusCode::SEE_OTHER);
    let card = app.scalar("SELECT MAX(id) AS value FROM accounts").await;

    // 1. 闲鱼售卖收入 +200.00（设为抵扣母账单）
    let sale_res = app
        .post(
            "/bills",
            &[
                ("account_id", wechat.to_string()),
                ("kind", "income".into()),
                ("amount", "200.00".into()),
                ("category", "工资".into()),
                ("note", "闲鱼卖键盘".into()),
                ("happened_at", "2026-10-15T10:00".into()),
                ("is_aa", "true".into()),
            ],
        )
        .await;
    assert_eq!(sale_res.status(), StatusCode::OK);
    let sale_id = app.scalar("SELECT MAX(id) AS value FROM bills").await;

    // 2. 普通运费支出 -12.00（跨账户挂钩到闲鱼收入）
    let shipping_res = app
        .post(
            "/bills",
            &[
                ("account_id", bank.to_string()),
                ("kind", "expense".into()),
                ("amount", "12.00".into()),
                ("category", "餐饮".into()),
                ("note", "顺丰运费".into()),
                ("happened_at", "2026-10-15T11:00".into()),
                ("aa_of_bill_id", sale_id.to_string()),
            ],
        )
        .await;
    assert_eq!(shipping_res.status(), StatusCode::OK);
    let shipping_id = app.scalar("SELECT MAX(id) AS value FROM bills").await;

    // 3. 包装费支出 -30.00，部分退款 +10.00（剩余实付 20.00），编辑挂钩到闲鱼收入
    let pack_id = app.create_expense(bank, "30.00", "防震包装").await;
    let pack_refund_res = app
        .post(
            &format!("/bills/{pack_id}/refund"),
            &[
                ("mode", "partial".into()),
                ("amount", "10.00".into()),
                ("happened_at", "2026-10-15T12:30".into()),
                ("note", "退多余纸箱".into()),
            ],
        )
        .await;
    assert_eq!(pack_refund_res.status(), StatusCode::OK);
    let pack_link_res = app
        .post(
            &format!("/bills/{pack_id}/edit"),
            &[
                ("aa_form_present", "1".into()),
                ("category", "餐饮".into()),
                ("note", "防震包装".into()),
                ("aa_of_bill_id", sale_id.to_string()),
            ],
        )
        .await;
    assert_eq!(pack_link_res.status(), StatusCode::SEE_OTHER);

    // 4. 分期支出 -40.00（信用卡 3 期），编辑挂钩到闲鱼收入
    let inst_res = app
        .post(
            "/bills",
            &[
                ("account_id", card.to_string()),
                ("kind", "expense".into()),
                ("amount", "40.00".into()),
                ("category", "餐饮".into()),
                ("note", "寄送配件分期".into()),
                ("happened_at", "2026-10-15T13:00".into()),
                ("use_installment", "true".into()),
                ("installment_term", "3".into()),
                ("installment_method", "equal_payment".into()),
                ("installment_annual_rate", "0".into()),
                ("installment_fee", "0".into()),
                ("installment_first_due_date", "2026-11-25".into()),
            ],
        )
        .await;
    assert_eq!(inst_res.status(), StatusCode::OK);
    let inst_id = app.scalar("SELECT MAX(id) AS value FROM bills").await;
    let inst_link_res = app
        .post(
            &format!("/bills/{inst_id}/edit"),
            &[
                ("aa_form_present", "1".into()),
                ("category", "餐饮".into()),
                ("note", "寄送配件分期".into()),
                ("aa_of_bill_id", sale_id.to_string()),
            ],
        )
        .await;
    assert_eq!(inst_link_res.status(), StatusCode::SEE_OTHER);

    // 5. 全额退款支出 -50.00 -> 自动挂钩子母账单显示划线，且不允许用于抵扣！
    let full_ref_exp_id = app.create_expense(bank, "50.00", "买错退货").await;
    let full_ref_res = app
        .post(
            &format!("/bills/{full_ref_exp_id}/refund"),
            &[
                ("mode", "full".into()),
                ("happened_at", "2026-10-15T14:00".into()),
                ("note", "全额退回".into()),
            ],
        )
        .await;
    assert_eq!(full_ref_res.status(), StatusCode::OK);
    let bad_link_full = app
        .post(
            &format!("/bills/{sale_id}/edit"),
            &[
                ("aa_form_present", "1".into()),
                ("account_id", wechat.to_string()),
                ("kind", "income".into()),
                ("amount", "200.00".into()),
                ("category", "工资".into()),
                ("note", "闲鱼卖键盘".into()),
                ("happened_at", "2026-10-15T10:00".into()),
                ("is_aa", "true".into()),
                ("aa_income_ids", full_ref_exp_id.to_string()),
            ],
        )
        .await;
    assert_eq!(bad_link_full.status(), StatusCode::BAD_REQUEST);

    // 6. 验证账单列表：
    // - 闲鱼收入净入账：200 - 12 - (30-10) - 40 = +128.00
    // - 包装费显示 支出(抵扣、部分退款)，划线 -30.00 -> -20.00
    // - 分期显示 支出(分期、抵扣)
    // - 全额退款自动划线 -50.00 -> CNY 0.00 且有子账单(1) / 母账单
    let bills_html = app.get("/bills").await.text().await.unwrap();
    assert!(
        bills_html.contains("<span>收入(抵扣)</span>"),
        "{bills_html}"
    );
    assert!(
        bills_html.contains(
            "line-through\">+CNY 200.00</span><span class=\"text-green-600\">+CNY 128.00</span>"
        ),
        "{bills_html}"
    );
    assert!(
        bills_html.contains(
            "line-through\">-CNY 12.00</span><span class=\"text-gray-400\">CNY 0.00</span>"
        ),
        "{bills_html}"
    );
    assert!(bills_html.contains("支出(抵扣、部分退款)"), "{bills_html}");
    assert!(
        bills_html.contains(
            "line-through\">-CNY 30.00</span><span class=\"text-gray-400\">CNY 0.00</span>"
        ),
        "{bills_html}"
    );
    assert!(bills_html.contains("支出(分期、抵扣)"), "{bills_html}");
    assert!(
        bills_html.contains(
            "line-through\">-CNY 50.00</span><span class=\"text-gray-400\">CNY 0.00</span>"
        ),
        "{bills_html}"
    );
    assert!(
        bills_html.contains(
            "line-through\">+CNY 50.00</span><span class=\"text-gray-400\">CNY 0.00</span>"
        ),
        "{bills_html}"
    );

    // 同组查看闲鱼收入组应包含闲鱼收入、顺丰运费、防震包装、退多余纸箱（二级退款）、分期配件
    let group_html = app
        .get(&format!("/bills?aa_group={sale_id}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(group_html.contains("闲鱼卖键盘"), "{group_html}");
    assert!(group_html.contains("顺丰运费"), "{group_html}");
    assert!(group_html.contains("防震包装"), "{group_html}");
    assert!(group_html.contains("退多余纸箱"), "{group_html}");
    assert!(group_html.contains("寄送配件分期"), "{group_html}");
    assert!(!group_html.contains("买错退货"), "{group_html}");

    // 统计页：总收入 +CNY 128.00，总支出 -CNY 0.00；微信详情页累计收入 +CNY 128.00；账户真实余额不受抵扣影响
    let stats_html = app
        .get("/statistics?start_date=2026-10-01&end_date=2026-10-31")
        .await
        .text()
        .await
        .unwrap();
    assert!(stats_html.contains("+CNY 128.00"), "{stats_html}");
    assert!(stats_html.contains("-CNY 0.00"), "{stats_html}");
    let wechat_html = app
        .get(&format!("/accounts/{wechat}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(wechat_html.contains("+CNY 128.00"), "{wechat_html}");
    assert_eq!(app.balance(wechat).await, "CNY 1200.00");
    assert_eq!(app.balance(bank).await, "CNY 968.00"); // 1000 - 12 - 30 + 10 - 50 + 50
    assert_eq!(app.balance(card).await, "CNY -40.00");

    // 7. 把已挂钩的部分退款包装费继续全额退完（再退 20.00）-> 自动解除抵扣挂钩，闲鱼净收入回升到 +148.00
    let pack_full_res = app
        .post(
            &format!("/bills/{pack_id}/refund"),
            &[
                ("mode", "full".into()),
                ("happened_at", "2026-10-15T15:00".into()),
                ("note", "包装费全退".into()),
            ],
        )
        .await;
    assert_eq!(pack_full_res.status(), StatusCode::OK);
    assert_eq!(
        app.scalar(&format!(
            "SELECT COALESCE(aa_of_bill_id, 0) AS value FROM bills WHERE id = {pack_id}"
        ))
        .await,
        0
    );
    let bills_after_full = app.get("/bills").await.text().await.unwrap();
    assert!(
        bills_after_full.contains("+CNY 148.00"),
        "{bills_after_full}"
    );

    // 8. 1 对 1 方向翻转（邮费 -15 为母单 + 售卖 +70 为唯一子单）：
    // 自动把净收入 +55.00 归属到售卖行（微信），邮费行显示 CNY 0.00，统计与账户汇总真实计入 +55.00！
    let postage_res = app
        .post(
            "/bills",
            &[
                ("account_id", bank.to_string()),
                ("kind", "expense".into()),
                ("amount", "15.00".into()),
                ("category", "餐饮".into()),
                ("note", "反挂邮费".into()),
                ("happened_at", "2026-10-16T09:00".into()),
                ("is_aa", "true".into()),
            ],
        )
        .await;
    assert_eq!(postage_res.status(), StatusCode::OK);
    let postage_id = app.scalar("SELECT MAX(id) AS value FROM bills").await;
    let merch_sale_res = app
        .post(
            "/bills",
            &[
                ("account_id", wechat.to_string()),
                ("kind", "income".into()),
                ("amount", "70.00".into()),
                ("category", "工资".into()),
                ("note", "反挂售卖".into()),
                ("happened_at", "2026-10-16T09:30".into()),
                ("aa_of_bill_id", postage_id.to_string()),
            ],
        )
        .await;
    assert_eq!(merch_sale_res.status(), StatusCode::OK);
    let merch_sale_id = app.scalar("SELECT MAX(id) AS value FROM bills").await;

    // 9. 1 对 1 收入反向超额抵扣：小单收入 +10.00（母单）挂钩唯一退货运费 -15.00（子单）：
    // 自动归属到运费行显示 -CNY 5.00，小单收入显示 CNY 0.00，且统计计入支出 -CNY 5.00！
    let tiny_sale_res = app
        .post(
            "/bills",
            &[
                ("account_id", wechat.to_string()),
                ("kind", "income".into()),
                ("amount", "10.00".into()),
                ("category", "工资".into()),
                ("note", "赔本小单".into()),
                ("happened_at", "2026-10-16T10:00".into()),
                ("is_aa", "true".into()),
            ],
        )
        .await;
    assert_eq!(tiny_sale_res.status(), StatusCode::OK);
    let tiny_sale_id = app.scalar("SELECT MAX(id) AS value FROM bills").await;
    let loss_ship_res = app
        .post(
            "/bills",
            &[
                ("account_id", bank.to_string()),
                ("kind", "expense".into()),
                ("amount", "15.00".into()),
                ("category", "餐饮".into()),
                ("note", "退货运费".into()),
                ("happened_at", "2026-10-16T11:00".into()),
                ("aa_of_bill_id", tiny_sale_id.to_string()),
            ],
        )
        .await;
    assert_eq!(loss_ship_res.status(), StatusCode::OK);
    let loss_ship_id = app.scalar("SELECT MAX(id) AS value FROM bills").await;

    let over_bills_html = app.get("/bills").await.text().await.unwrap();
    // 1 对 1 翻转：+70 售卖显示 +55.00，-15 邮费显示 CNY 0.00
    assert!(
        over_bills_html.contains(
            "line-through\">+CNY 70.00</span><span class=\"text-green-600\">+CNY 55.00</span>"
        ),
        "{over_bills_html}"
    );
    assert!(
        over_bills_html.contains(
            "line-through\">-CNY 15.00</span><span class=\"text-gray-400\">CNY 0.00</span>"
        ),
        "{over_bills_html}"
    );
    // 1 对 1 翻转：-15 退货运费显示 -5.00，+10 小单收入显示 CNY 0.00
    assert!(
        over_bills_html.contains(
            "line-through\">-CNY 15.00</span><span class=\"text-red-600\">-CNY 5.00</span>"
        ),
        "{over_bills_html}"
    );
    assert!(
        over_bills_html.contains(
            "line-through\">+CNY 10.00</span><span class=\"text-gray-400\">CNY 0.00</span>"
        ),
        "{over_bills_html}"
    );
    let merch_detail_html = app
        .get(&format!("/bills/{merch_sale_id}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(
        merch_detail_html.contains("text-green-600\">+CNY 55.00</div>"),
        "{merch_detail_html}"
    );
    let loss_detail_html = app
        .get(&format!("/bills/{loss_ship_id}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(
        loss_detail_html.contains("text-red-600\">-CNY 5.00</div>"),
        "{loss_detail_html}"
    );
    // 统计页合计：原闲鱼 148 + 反挂售卖 55 = +203.00 收入；退货运费净亏 = -5.00 支出
    let final_stats_html = app
        .get("/statistics?start_date=2026-10-01&end_date=2026-10-31")
        .await
        .text()
        .await
        .unwrap();
    assert!(
        final_stats_html.contains("+CNY 203.00"),
        "{final_stats_html}"
    );
    assert!(final_stats_html.contains("-CNY 5.00"), "{final_stats_html}");
    // 微信账户汇总：148 + 55 = +203.00（跨账户反挂子单也能准确算入微信收入！）
    let wechat_final_html = app
        .get(&format!("/accounts/{wechat}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(
        wechat_final_html.contains("+CNY 203.00"),
        "{wechat_final_html}"
    );
    let _ = shipping_id;
}

#[tokio::test]
async fn transit_card_topup_category_lock_and_metro_map_upload_flow() {
    let app = TestApp::start().await;

    // 1. 创建储值卡（勾选交通卡）、花呗（信贷服务）和普通银行卡
    let transit_res = app
        .post(
            "/accounts",
            &[
                ("name", "哈尔滨交通卡".into()),
                ("account_kind", "stored_value".into()),
                ("currency", "CNY".into()),
                ("card_number", String::new()),
                ("account_username", String::new()),
                ("credit_limit", "0".into()),
                ("billing_day", "1".into()),
                ("repayment_day", "20".into()),
                ("transfer_fee_rate", "0".into()),
                ("is_transit_card", "true".into()),
                ("note", "手机 NFC".into()),
            ],
        )
        .await;
    assert_eq!(transit_res.status(), StatusCode::SEE_OTHER);
    let transit_id = app.scalar("SELECT MAX(id) AS value FROM accounts").await;

    let huabei_res = app
        .post(
            "/accounts",
            &[
                ("name", "花呗".into()),
                ("account_kind", "credit_service".into()),
                ("currency", "CNY".into()),
                ("card_number", String::new()),
                ("account_username", String::new()),
                ("credit_limit", "2000.00".into()),
                ("billing_day", "20".into()),
                ("repayment_day", "10".into()),
                ("transfer_fee_rate", "0".into()),
                ("note", String::new()),
            ],
        )
        .await;
    assert_eq!(huabei_res.status(), StatusCode::SEE_OTHER);
    let huabei_id = app.scalar("SELECT MAX(id) AS value FROM accounts").await;

    let bank_id = app.create_account("招商银行", "bank", "0").await;

    let accounts_html = app.get("/accounts").await.text().await.unwrap();
    assert!(accounts_html.contains("哈尔滨交通卡"), "{accounts_html}");
    assert!(accounts_html.contains("交通卡"), "{accounts_html}");

    // 2. 记一笔页面包含充值栏、交通卡标记和无括号的「出行方式」
    let quick_html = app.get("/bills/new").await.text().await.unwrap();
    assert!(
        quick_html.contains("data-quick-mode=\"topup\""),
        "{quick_html}"
    );
    assert!(
        quick_html.contains("data-transit-card=\"1\""),
        "{quick_html}"
    );
    assert!(quick_html.contains(">出行方式<"), "{quick_html}");
    assert!(!quick_html.contains("自动生成备注"), "{quick_html}");

    // 3. 用花呗给交通卡充值：实付 9.50，到账 10.00（优惠 0.50）
    let topup_res = app
        .post(
            "/transfers/topup",
            &[
                ("from_account_id", huabei_id.to_string()),
                ("to_account_id", transit_id.to_string()),
                ("amount", "9.50".into()),
                ("to_amount", "10.00".into()),
                ("happened_at", "2026-10-18T08:00".into()),
                ("note", "立减0.5元".into()),
            ],
        )
        .await;
    assert_eq!(topup_res.status(), StatusCode::OK);
    assert_eq!(app.balance(huabei_id).await, "CNY -9.50");
    assert_eq!(app.balance(transit_id).await, "CNY 10.00");

    // 不能充值到非储值卡账户；不能超出花呗授信额度
    let bad_target = app
        .post(
            "/transfers/topup",
            &[
                ("from_account_id", huabei_id.to_string()),
                ("to_account_id", bank_id.to_string()),
                ("amount", "10.00".into()),
                ("to_amount", "10.00".into()),
                ("happened_at", "2026-10-18T08:05".into()),
            ],
        )
        .await;
    assert_eq!(bad_target.status(), StatusCode::BAD_REQUEST);

    let over_limit = app
        .post(
            "/transfers/topup",
            &[
                ("from_account_id", huabei_id.to_string()),
                ("to_account_id", transit_id.to_string()),
                ("amount", "2500.00".into()),
                ("to_amount", "2500.00".into()),
                ("happened_at", "2026-10-18T08:10".into()),
            ],
        )
        .await;
    assert_eq!(over_limit.status(), StatusCode::BAD_REQUEST);

    // 账单页、账户详情页与统计页验证（充值不计入普通收支，单条展示）
    let bills_html = app.get("/bills").await.text().await.unwrap();
    assert!(bills_html.contains("充值"), "{bills_html}");
    assert!(bills_html.contains("CNY 9.50 → CNY 10.00"), "{bills_html}");
    let transit_detail = app
        .get(&format!("/accounts/{transit_id}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(transit_detail.contains("充值到账"), "{transit_detail}");
    let huabei_detail = app
        .get(&format!("/accounts/{huabei_id}"))
        .await
        .text()
        .await
        .unwrap();
    assert!(huabei_detail.contains("充值支付"), "{huabei_detail}");
    let stats_html = app
        .get("/statistics?start_date=2026-10-01&end_date=2026-10-31")
        .await
        .text()
        .await
        .unwrap();
    assert!(stats_html.contains("+CNY 0.00"), "{stats_html}");
    assert!(stats_html.contains("-CNY 0.00"), "{stats_html}");
    let dashboard_html = app.get("/dashboard").await.text().await.unwrap();
    assert!(dashboard_html.contains("9.50"), "{dashboard_html}");

    // 4. 交通卡支出强制校验分类为「交通」
    let bad_cat = app
        .post(
            "/bills",
            &[
                ("account_id", transit_id.to_string()),
                ("kind", "expense".into()),
                ("amount", "5.40".into()),
                ("category", "餐饮".into()),
                ("note", "误选餐饮".into()),
                ("happened_at", "2026-10-18T09:00".into()),
            ],
        )
        .await;
    assert_eq!(bad_cat.status(), StatusCode::BAD_REQUEST);

    let ok_transit = app
        .post(
            "/bills",
            &[
                ("account_id", transit_id.to_string()),
                ("kind", "expense".into()),
                ("amount", "5.40".into()),
                ("category", "交通".into()),
                ("note", "地铁 (长庆 - 农科院农大)".into()),
                ("happened_at", "2026-10-18T09:00".into()),
            ],
        )
        .await;
    assert_eq!(ok_transit.status(), StatusCode::OK);
    assert_eq!(app.balance(transit_id).await, "CNY 4.60");

    // 记一笔页面本地联想自动包含刚记录的地铁站点
    let quick_after = app.get("/bills/new").await.text().await.unwrap();
    assert!(quick_after.contains("长庆"), "{quick_after}");
    assert!(quick_after.contains("农科院农大"), "{quick_after}");

    // 5. 地铁图城市目录 + 上传高德 JSON + 命中持久缓存
    let cities_res = app.get("/metro/cities").await;
    assert_eq!(cities_res.status(), StatusCode::OK);
    let cities: Value = cities_res.json().await.unwrap();
    let arr = cities.as_array().unwrap();
    assert!(arr
        .iter()
        .any(|c| c["code"] == "8100" && c["name"] == "香港"));
    assert!(arr
        .iter()
        .any(|c| c["code"] == "2301" && c["name"] == "哈尔滨"));

    let amap_payload = json!({
        "s": "哈尔滨地铁",
        "l": [{
            "ln": "1号线",
            "cl": "e60012",
            "st": [
                { "n": "长庆", "p": "100 200", "t": "0" },
                { "n": "农科院农大", "p": "300 200", "t": "1" }
            ]
        }]
    });
    let upload_res = app
        .client
        .post(format!("{}/metro/maps/2301/upload", app.url))
        .header(header::COOKIE, &app.cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(amap_payload.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(upload_res.status(), StatusCode::OK);
    let upload_json: Value = upload_res.json().await.unwrap();
    assert_eq!(upload_json["ok"], true);
    assert_eq!(upload_json["source"], "upload");
    assert_eq!(
        upload_json["map"]["lines"][0]["stations"][0]["name"],
        "长庆"
    );

    let cached_res = app.get("/metro/maps/2301").await;
    assert_eq!(cached_res.status(), StatusCode::OK);
    let cached_json: Value = cached_res.json().await.unwrap();
    assert_eq!(cached_json["source"], "upload");
    assert_eq!(
        cached_json["map"]["lines"][0]["stations"][1]["name"],
        "农科院农大"
    );
}
