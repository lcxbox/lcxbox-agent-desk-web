//! One compiled expression per search, with offsets into the original UTF-8.
use desk_agent_protocol::{AgentError, AgentErrorKind};

pub fn valid_query(query: &str, max_bytes: usize) -> bool {
    !query.is_empty()
        && query.len() <= max_bytes
        && !query.chars().any(|ch| ch.is_control() && ch != '\t')
}

#[derive(Debug)]
pub enum SearchMatcher {
    Literal(String),
    Regex(regex::Regex),
}

impl SearchMatcher {
    pub fn build(query: &str, use_regex: bool, case_sensitive: bool) -> Result<Self, AgentError> {
        let invalid = |message| AgentError {
            kind: AgentErrorKind::InvalidInput,
            message,
            retryable: false,
            safe_for_model: true,
            error_code: None,
        };
        if !valid_query(query, usize::MAX) {
            return Err(invalid(
                "Use a nonempty, single-line query without control characters.".into(),
            ));
        }
        if !use_regex && case_sensitive {
            return Ok(Self::Literal(query.into()));
        }
        let escaped;
        let expr = if use_regex {
            query
        } else {
            escaped = regex::escape(query);
            &escaped
        };
        regex::RegexBuilder::new(expr)
            .case_insensitive(!case_sensitive)
            .size_limit(1 << 20)
            .dfa_size_limit(1 << 20)
            .build()
            .map(Self::Regex)
            .map_err(|_| invalid(if use_regex {
                "Invalid search regex pattern or expression too large. Simplify the expression or set regex=false for literal text.".into()
            } else { "Literal query exceeds the matcher limit. Shorten it.".into() }))
    }

    pub fn device(
        query: Option<&str>,
        regex: bool,
        case_sensitive: bool,
        allow_broad: bool,
    ) -> Result<Option<Self>, AgentError> {
        let Some(query) = query else { return Ok(None) };
        let matcher = Self::build(query, regex, case_sensitive)?;
        if !allow_broad && matcher.matches_line("") {
            return Err(AgentError {
                kind: AgentErrorKind::InvalidInput,
                message: "Use a query that cannot match empty text or an allowed explicit filter."
                    .into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            });
        }
        Ok(Some(matcher))
    }

    pub fn ui_fields(&self, name: Option<&str>, native_id: Option<&str>, role: &str) -> bool {
        if name
            .into_iter()
            .chain(native_id)
            .chain([role])
            .any(|s| self.matches_line(s))
        {
            return true;
        }
        let normalized = role.to_ascii_lowercase();
        let mut aliases = if normalized.contains("datetime")
            || normalized.contains("datepicker")
            || normalized.contains("日期")
            || normalized.contains("时间")
        {
            "日期 时间 日期选择器 时间选择器 date time datepicker timepicker".to_string()
        } else if normalized.contains("popover")
            || normalized.contains("dialog")
            || normalized.contains("sheet")
            || normalized.contains("对话框")
            || normalized.contains("弹层")
        {
            "弹层 弹窗 对话框 popover popup dialog sheet".to_string()
        } else if normalized.contains("textfield")
            || normalized.contains("textarea")
            || normalized == "edit"
            || normalized.contains("编辑")
            || normalized.contains("输入框")
        {
            "文本 输入框 编辑框 text input field edit".to_string()
        } else if normalized.contains("button") || normalized.contains("按钮") {
            "按钮 button".to_string()
        } else if normalized.contains("checkbox") || normalized.contains("复选框") {
            "复选框 checkbox".to_string()
        } else if normalized.contains("combobox") || normalized.contains("组合框") {
            "下拉框 组合框 combobox dropdown".to_string()
        } else {
            String::new()
        };
        if normalized.contains("window") || normalized.contains("窗口") {
            if !aliases.is_empty() {
                aliases.push(' ');
            }
            aliases.push_str("窗口 window");
        }
        aliases.split_whitespace().any(|s| self.matches_line(s))
    }

    pub fn find(&self, text: &str) -> Option<std::ops::Range<usize>> {
        match self {
            Self::Literal(s) => text.find(s).map(|pos| pos..pos + s.len()),
            Self::Regex(re) => re.find(text).map(|m| m.range()),
        }
    }

    pub fn matches_line(&self, text: &str) -> bool {
        match self {
            Self::Literal(s) => text.contains(s),
            Self::Regex(re) => re.is_match(text),
        }
    }
}

#[derive(Debug)]
pub struct DirectoryMatcher {
    matcher: SearchMatcher,
    target: desk_agent_protocol::computer_use::DirectoryQueryTarget,
}

impl DirectoryMatcher {
    pub fn build(
        params: &desk_agent_protocol::computer_use::DirectoryQuery,
    ) -> Result<Self, AgentError> {
        if !valid_query(
            &params.query,
            desk_agent_protocol::computer_use::MAX_FILE_SEARCH_QUERY_BYTES,
        ) {
            return Err(AgentError {
                kind: AgentErrorKind::InvalidInput,
                message: "Invalid directory query. Supply a single-line pattern of 1 to 512 bytes."
                    .into(),
                retryable: false,
                safe_for_model: true,
                error_code: None,
            });
        }
        Ok(Self {
            matcher: SearchMatcher::build(&params.query, params.regex, params.case_sensitive)?,
            target: params.query_target,
        })
    }

    pub fn matches(&self, path: &str) -> bool {
        use desk_agent_protocol::computer_use::DirectoryQueryTarget;
        self.matcher.matches_line(match self.target {
            DirectoryQueryTarget::Name => path.rsplit('/').next().unwrap_or(path),
            DirectoryQueryTarget::RelativePath => path,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn search_matcher_preserves_offsets_and_literal_syntax() {
        let literal = SearchMatcher::build("k.(|", false, false).unwrap();
        assert_eq!(literal.find("中K.(|"), Some(3..9));
        assert!(!literal.matches_line("Kxx"));
        assert!(SearchMatcher::build("k.(|", true, false).is_err());
        assert!(
            SearchMatcher::build("Save|保存", true, false)
                .unwrap()
                .matches_line("保存")
        );
        assert!(
            !SearchMatcher::build("a|b", false, true)
                .unwrap()
                .matches_line("a")
        );
        assert!(SearchMatcher::build("x\ny", false, true).is_err());
    }
}
