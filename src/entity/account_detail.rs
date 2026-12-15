use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "account_details")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub account_id: i64,
    pub card_number: String,
    pub account_username: String,
    /// 授信额（整数分密文），非信用类账户加密保存 0
    pub credit_limit: String,
    /// 账单日 1..=31，非信用类账户为 0
    pub billing_day: i32,
    /// 下次生效的账单日；已有账单日仍作为当前基准
    pub pending_billing_day: Option<i32>,
    /// 按客户端时区的日历日期生效，无需后台任务
    pub billing_day_effective_on: Option<Date>,
    /// 还款日 1..=31；0 表示跟随账单日，非信用类账户也为 0
    pub repayment_day: i32,
    /// 账单日割接方式："next_cycle" | "current_cycle" | "cutoff_time" | ""（旧库未配置，按账户类型回退）
    #[sea_orm(default_value = "")]
    pub billing_cutoff_mode: String,
    /// 账单日按时刻割接时的本地截止时间（HH:MM），仅 cutoff_time 模式使用
    #[sea_orm(default_value = "")]
    pub billing_cutoff_time: String,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::account::Entity",
        from = "Column::AccountId",
        to = "super::account::Column::Id",
        on_update = "Cascade",
        on_delete = "Cascade"
    )]
    Account,
}

impl Related<super::account::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Account.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
