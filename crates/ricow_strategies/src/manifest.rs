//! 策略清单类型 (070 从 bin crate `strategies/catalog.rs` 下沉)。
//!
//! 清单是**表现层数据**: 描述策略的中文名/说明/参数 schema, 仅供
//! CLI 帮助与界面表单渲染。引擎与绑定层不读清单 (架构铁律: 引擎零策略参数名)。

use ricow_strategy::{BacktestToml, ConfigValue};
use serde::{Deserialize, Serialize};

/// 参数类型(驱动 UI 表单渲染)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParamType {
    #[serde(rename = "f64")]
    Float,
    #[serde(rename = "i64")]
    Int,
    #[serde(rename = "string")]
    Str,
    #[serde(rename = "bool")]
    Bool,
    #[serde(rename = "enum")]
    Enum,
}

/// 一个参数的展示元数据。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestParam {
    /// 参数键名(与策略实现读取的键一致)。
    pub key: String,
    /// 中文名(默认语言)。
    pub name: String,
    /// 英文名(可选): UI 英文态优先展示, 缺省回退中文名(与清单顶层 `name_en` 同规则)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_en: Option<String>,
    /// 类型。
    #[serde(rename = "type")]
    pub ty: ParamType,
    /// 说明(默认语言)。
    pub desc: String,
    /// 英文说明(可选, 同 `name_en` 回退规则)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc_en: Option<String>,
    /// 默认值(UI 预填; 与策略代码兜底一致, 由一致性单测兜底)。
    /// `skip_serializing_if`: 无默认值时不出现在序列化结果里 (TOML 无 null; JSON 也保持精简)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<ConfigValue>,
    /// 是否必填。
    #[serde(default)]
    pub required: bool,
    /// 枚举项(仅 ty == Enum)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
    /// 分组名(可选, 表现层数据): UI 表单按组渲染小节标题。
    /// 声明顺序即表单顺序, 分组按首次出现顺序排列; 同名分组应连续声明。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

/// 一份策略清单。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrategyManifest {
    /// 英文标识, 全局唯一(`--strategy <id>` 与实例 TOML 的 type 都用它)。
    pub id: String,
    /// 中文名(UI 标题)。
    pub name: String,
    /// 英文名(可选): UI 英文态优先展示, 缺省回退中文名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_en: Option<String>,
    /// 市场: "spot" | "futures"。
    pub market: String,
    /// 一句话说明。
    pub summary: String,
    /// 英文一句话说明(可选, 同 `name_en` 回退规则)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_en: Option<String>,
    /// 长说明(可选)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// 英文长说明(可选, 同 `name_en` 回退规则)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_en: Option<String>,
    /// 适用场景(可选)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suitable: Option<String>,
    /// 不适用场景(可选)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsuitable: Option<String>,
    /// 参数列表(声明顺序即表单顺序)。
    #[serde(default)]
    pub params: Vec<ManifestParam>,
    /// 持仓模式 (可选): "one-way" (缺省) | "hedge" —— 回填 config 用。
    #[serde(default)]
    pub position_mode: Option<String>,
    /// 默认杠杆 (可选): 直跑路径无 `[backtest]` 段时回填 `leverage`。
    #[serde(default)]
    pub default_leverage: Option<f64>,
    /// `[backtest]` 段: 回测引擎参数持久默认 (如 margin_mode), 由 resolve_builtin 合并进 config。
    #[serde(default)]
    pub backtest: Option<BacktestToml>,
}

impl StrategyManifest {
    /// 解析清单 TOML 并做基础校验(id 非空 / market 合法 / 参数 key 非空)。
    pub fn parse(toml_str: &str) -> Result<Self, String> {
        let mut m: StrategyManifest =
            toml::from_str(toml_str).map_err(|e| format!("清单解析失败: {e}"))?;
        if m.id.is_empty() {
            return Err("清单缺 id".to_string());
        }
        if m.market != "spot" && m.market != "futures" {
            return Err(format!("清单 {} 的 market 非法: {}", m.id, m.market));
        }
        if m.params.iter().any(|p| p.key.is_empty()) {
            return Err(format!("清单 {} 有参数缺 key", m.id));
        }
        // 分组名不校验内容, 但统一 trim 归一: 空白组名按 None 处理,
        // 非空组名写回 trim 值, 免得「名字」与「名字␣」被表单当成两个分组。
        for p in &mut m.params {
            if let Some(g) = p.group.take() {
                let t = g.trim();
                if !t.is_empty() {
                    p.group = Some(t.to_string());
                }
            }
        }
        Ok(m)
    }

    /// 校验清单市场与所在目录一致。
    pub fn check_dir(&self, dir: &str) -> Result<(), String> {
        if self.market != dir {
            return Err(format!(
                "策略 {} 的 market={} 与目录 {} 不一致",
                self.id, self.market, dir
            ));
        }
        Ok(())
    }
}
