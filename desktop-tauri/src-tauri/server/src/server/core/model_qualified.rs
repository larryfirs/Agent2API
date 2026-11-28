//! 三段限定模型名 `provider/账号名/model` 的解析（强制三段入口）。
//!
//! ── 解决什么 ──────────────────────────────────────────────
//! 多提供商之后，同一个对外模型名可能同时挂在好几家、每家又有多个账号。
//! 裸名请求的承载者由运行时路由决定，客户端无法事先知道自己用的是
//! 「哪家、哪个账号」的那个模型。三段限定名把这三件事写进 model 字段：
//! `zcode-magpie/我的号/GLM-5.4`，让路由完全确定。
//!
//! ── 只在入口调用 ──────────────────────────────────────────
//! 本模块只做「字符串 → (provider id, 账号 id, 裸模型名)」的解析。
//! 裸模型名写回请求体后，内部链路（冷却键、统计、压缩/标题路由、思考等级）
//! 看到的仍是它原来的形态，一行都不用改。
//!
//! 账号名是**可读别名**：解析时按展示名（displayName）查到稳定账号 id，
//! 再用 id 钉住转发 —— 账号名能改、可能重名，id 才是对得上请求的键。
//! 查不到 / 重名都明确报错，绝不猜。

use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

use crate::server::core::account_store::AccountStore;
use crate::server::core::custom_providers;
use crate::server::core::providers;
use crate::server::core::routing;
use crate::server::errors::GatewayError;

/// 三段名解析结果：裸模型名 + 钉住的 provider / 账号。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualifiedModel {
    /// 裸模型名（写回请求体，交给 `pipeline::resolve_model` 继续解析）。
    pub model: String,
    /// 解析出来的 provider id（注册表 / 插件 / 自定义家里的规范 id）。
    pub provider: String,
    /// 账号 id（由账号名查到，钉住转发用）。
    pub account_id: String,
    /// 命中的账号展示名（日志用）。
    pub account_name: String,
}

/// 仅测试用：关闭三段门禁，让存量回归测试仍能用裸名验证多候选 / 故障转移语义。
/// 生产代码永不调用；只由 `native_gateway_tests` 在隔离进程里设置。
static ENFORCE: AtomicBool = AtomicBool::new(true);

/// 三段门禁是否启用（生产恒 true）。
pub fn enforcement_enabled() -> bool {
    ENFORCE.load(Ordering::Relaxed)
}

/// 仅测试用：设置门禁开关。
pub fn set_enforcement(enabled: bool) {
    ENFORCE.store(enabled, Ordering::Relaxed);
}

/// 格式错误（缺 model / 不是三段）。文案给可复制的例子。
pub fn format_error() -> GatewayError {
    GatewayError::with_status(
        400,
        "模型必须用「提供商/账号名/模型」三段格式指定，例如 提供商/我的账号/GLM-5.4",
    )
    .with_code("invalid_model")
}

/// 切分三段名。中间的段用 `/` 拼回账号名 —— 兼容备注名里自带斜杠的情况。
pub fn split(raw: &str) -> Option<(&str, String, &str)> {
    let parts: Vec<&str> = raw.split('/').map(str::trim).collect();
    if parts.len() < 3 {
        return None;
    }
    let provider = parts[0];
    let model = parts[parts.len() - 1];
    let account = parts[1..parts.len() - 1].join("/");
    if provider.is_empty() || account.trim().is_empty() || model.is_empty() {
        return None;
    }
    Some((provider, account.trim().to_string(), model))
}

/// provider 匹配用的规范化：小写 + 只留字母数字。
/// 于是 `ZCode · Magpie` / `zcode-magpie` / `ZCODE_MAGPIE` 都归到同一串。
fn normalize(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// 所有已知 provider id（注册表 + 插件 runtime + 自定义家）。
fn candidate_provider_ids() -> Vec<String> {
    let mut ids: Vec<String> = providers::PROVIDERS
        .iter()
        .map(|meta| meta.id.to_string())
        .collect();
    for id in providers::executable_provider_ids() {
        if !ids.iter().any(|known| known.eq_ignore_ascii_case(&id)) {
            ids.push(id);
        }
    }
    for provider in custom_providers::list() {
        if let Some(id) = provider.get("id").and_then(Value::as_str) {
            if !ids.iter().any(|known| known.eq_ignore_ascii_case(id)) {
                ids.push(id.to_string());
            }
        }
    }
    ids
}

/// provider 段 → provider id。同时接受 provider id 与展示名
/// （忽略大小写、空格与标点）。
pub fn resolve_provider_id(segment: &str) -> Option<String> {
    let needle = normalize(segment);
    if needle.is_empty() {
        return None;
    }
    for id in candidate_provider_ids() {
        if normalize(&id) == needle || normalize(&providers::label_of(&id)) == needle {
            return Some(id);
        }
    }
    None
}

/// 账号公开形态上的稳定 id。
fn account_key(account: &Value) -> &str {
    account.get("id").and_then(Value::as_str).unwrap_or("")
}

/// 从账号公开形态数组里按「账号段」定位账号：id 精确匹配优先，名字回落。
///
/// 0 个匹配 / 多个同名都明确报错，绝不猜。抽成纯函数便于单测（无需 store）。
fn match_account(accounts: &[Value], account_seg: &str, provider_seg: &str) -> Result<Value, GatewayError> {
    // 账号 id 精确匹配优先：用户若恰好写的是 id，能消除同名账号的歧义。
    let by_id: Vec<&Value> = accounts
        .iter()
        .filter(|account| account_key(account).eq_ignore_ascii_case(account_seg))
        .collect();
    if by_id.len() == 1 {
        return Ok(by_id[0].clone());
    }

    // 否则按展示名匹配（与账号页显示一致）。
    let by_name: Vec<&Value> = accounts
        .iter()
        .filter(|account| {
            routing::account_name(account, account_key(account)).eq_ignore_ascii_case(account_seg)
        })
        .collect();
    if by_name.is_empty() {
        return Err(GatewayError::with_status(
            404,
            format!(
                "提供商「{provider_seg}」下没有名为「{account_seg}」的账号，请到「账号」页核对账号名"
            ),
        ));
    }
    if by_name.len() > 1 {
        let ids = by_name
            .iter()
            .map(|account| account_key(account))
            .collect::<Vec<_>>()
            .join("、");
        return Err(GatewayError::with_status(
            400,
            format!(
                "提供商「{provider_seg}」下有多个名为「{account_seg}」的账号（{ids}），请在「账号」页改成不同的备注名"
            ),
        ));
    }
    Ok(by_name[0].clone())
}

/// 完整解析：三段名 + 账号名 → 稳定账号 id。
pub fn resolve(raw: &str, store: &AccountStore) -> Result<QualifiedModel, GatewayError> {
    let raw = raw.trim();
    let Some((provider_seg, account_seg, model)) = split(raw) else {
        return Err(format_error());
    };
    let Some(provider) = resolve_provider_id(provider_seg) else {
        return Err(GatewayError::with_status(
            400,
            format!("提供商「{provider_seg}」不存在，请在「账号」页查看已添加的提供商"),
        ));
    };
    let accounts = store.accounts_for_provider(&provider);
    let account = match_account(&accounts, &account_seg, provider_seg)?;
    let id = account_key(&account).to_string();
    Ok(QualifiedModel {
        model: model.to_string(),
        provider,
        account_name: routing::account_name(&account, &id),
        account_id: id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_three_parts() {
        assert_eq!(
            split("zcode/我的号/GLM-5.4"),
            Some(("zcode", "我的号".to_string(), "GLM-5.4"))
        );
    }

    #[test]
    fn split_joins_middle_segments_into_account() {
        assert_eq!(
            split("zcode/a/b/GLM"),
            Some(("zcode", "a/b".to_string(), "GLM"))
        );
    }

    #[test]
    fn split_rejects_less_than_three() {
        assert_eq!(split("GLM-5.4"), None);
        assert_eq!(split("zcode/GLM-5.4"), None);
    }

    #[test]
    fn normalize_ignores_case_and_punctuation() {
        assert_eq!(normalize("ZCode · Magpie"), "zcodemagpie");
        assert_eq!(normalize("zcode-magpie"), "zcodemagpie");
    }

    #[test]
    fn provider_id_matches_id_and_label() {
        assert_eq!(resolve_provider_id("zcode"), Some("zcode".to_string()));
        assert_eq!(resolve_provider_id("ZCODE"), Some("zcode".to_string()));
        assert_eq!(
            resolve_provider_id("WorkBuddy 国内版"),
            Some("workbuddy".to_string())
        );
        assert_eq!(resolve_provider_id("不存在"), None);
    }

    fn accounts() -> Vec<Value> {
        vec![
            serde_json::json!({"id": "acc-1", "displayName": "我的号", "name": "我的号"}),
            serde_json::json!({"id": "acc-2", "displayName": "工作号", "name": "工作号"}),
        ]
    }

    #[test]
    fn match_account_by_display_name() {
        let found = match_account(&accounts(), "工作号", "zcode").unwrap();
        assert_eq!(account_key(&found), "acc-2");
    }

    #[test]
    fn match_account_prefers_exact_id() {
        let found = match_account(&accounts(), "acc-1", "zcode").unwrap();
        assert_eq!(account_key(&found), "acc-1");
    }

    #[test]
    fn match_account_not_found_is_error() {
        let error = match_account(&accounts(), "不存在", "zcode").unwrap_err();
        assert_eq!(error.http_status(), 404);
    }

    #[test]
    fn match_account_duplicate_name_is_error() {
        let dup = vec![
            serde_json::json!({"id": "a", "displayName": "同名", "name": "同名"}),
            serde_json::json!({"id": "b", "displayName": "同名", "name": "同名"}),
        ];
        let error = match_account(&dup, "同名", "zcode").unwrap_err();
        assert_eq!(error.http_status(), 400);
        assert!(error.message.contains("a、b"), "{}", error.message);
    }
}
