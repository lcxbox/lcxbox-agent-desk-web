//! Counters belong to one loop, including all calls in a model response.
use super::*;
use crate::{
    chat::ToolCall,
    file_handles::{TextReadKey, text_read_key},
};

#[derive(Default)]
pub(super) struct Counts {
    totals: HashMap<String, u32>,
    windows: HashMap<Option<TextReadKey>, u32>,
}

impl Counts {
    pub(super) fn remaining(&self, name: &str, limit: u32) -> u32 {
        limit.saturating_sub(self.totals.get(name).copied().unwrap_or(0))
    }

    /// Return the previous count so an atomic batch can admit all calls or none.
    pub(super) fn add(&mut self, name: &str, amount: usize) -> u32 {
        let total = self.totals.entry(name.to_owned()).or_default();
        let prior = *total;
        *total = prior.saturating_add(u32::try_from(amount).unwrap_or(u32::MAX));
        prior
    }

    pub(super) fn exceeded(
        &mut self,
        session: &PersistedAgentSession,
        call: &ToolCall,
        limit: u32,
        steps: u32,
    ) -> bool {
        let prior = self.add(&call.name, 1);
        if call.name != crate::tool_names::READ_TEXT_FILE {
            return prior >= limit;
        }
        // Distinct windows are progress, but a single response can contain many.
        if prior >= steps.max(limit) {
            return true;
        }
        // Unresolvable requests share one bucket, even if the alias changes.
        let visits = self
            .windows
            .entry(text_read_key(session, call))
            .or_default();
        *visits += 1;
        *visits > limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn read(args: Value) -> ToolCall {
        ToolCall {
            name: crate::tool_names::READ_TEXT_FILE.into(),
            id: "call".into(),
            arguments_json: args.to_string(),
        }
    }

    #[test]
    fn text_reads_share_aliases_but_allow_progress_with_a_total_cap() {
        let mut s = crate::file_handles::tests::session();
        let root = crate::file_model_input::tests::approve_directory(&mut s, "grant");
        crate::file_handles::tests::list(&mut s, "list", &root, "grant");
        let mut counts = Counts::default();
        for i in 0..40 {
            let args = json!({"directory":"d1", "relative_path":format!("file-{}.txt",i%14), "start_line": 1 + (i / 14)*50 });
            assert!(!counts.exceeded(&s, &read(args), 20, 40));
        }
        assert!(counts.exceeded(&s, &read(json!({"file":"f1"})), 20, 40));
        let mut counts = Counts::default();
        let mut blocked = |args| counts.exceeded(&s, &read(args), 2, 40);
        assert!(!blocked(
            json!({"directory":"d1","relative_path":"notes.txt"})
        ));
        assert!(!blocked(json!({"file":"f1","start_line":21})));
        assert!(!blocked(
            json!({"file":"f1","start_line":1,"max_lines":10,"query":null})
        ));
        assert!(!blocked(
            json!({"file":"f1","ranges":[{"start_line":6,"end_line":10},{"start_line":1,"end_line":5}]})
        ));
        assert!(blocked(
            json!({"directory":"d1","relative_path":"notes.txt","ranges":[{"start_line":1,"end_line":10}]})
        ));
        assert!(!blocked(json!({"file":"f1","start_line":1,"max_lines":11})));
        assert!(!blocked(json!({"file":"f1","start_byte":0})));
        assert!(blocked(json!({"file":"f1"})));
        assert!(!blocked(json!({"file":"f1","start_byte":21})));
        assert!(!blocked(
            json!({"file":"f1","query":"word","regex":true,"case_sensitive":false})
        ));
        assert!(!blocked(
            json!({"file":"f1","query":"word","case_sensitive":false,"max_matches":1})
        ));
        assert!(blocked(
            json!({"file":"f1","query":"word","case_sensitive":false,"context_lines":0})
        ));
        assert!(!blocked(
            json!({"file":"f1","query":"word","regex":false,"case_sensitive":false})
        ));
        for _ in 0..2 {
            assert!(!blocked(
                json!({"file":"f1","query":"\\D","case_sensitive":false})
            ));
        }
        assert!(!blocked(
            json!({"file":"f1","query":"\\d","case_sensitive":false})
        ));
        assert!(!blocked(json!({"file":"f1","query":"word"})));
        assert!(!blocked(json!({"file":"f9"})));
        assert!(!blocked(json!({"file":"f1","query":"word","start_line":2})));
        assert!(blocked(
            json!({"directory":"d1","relative_path":"../other"})
        ));
    }
}
