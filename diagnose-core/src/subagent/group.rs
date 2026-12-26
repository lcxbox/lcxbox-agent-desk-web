//! The source context of a main conversation's current work: owner input, a
//! goal segment, a scheduled run or a resume. It holds the budget of the main
//! conversation's calls under that source, and tasks assigned under it record
//! its id, so the host can cancel them when a goal or scheduled run ends.

use serde::{Deserialize, Serialize};

use super::{
    DelegationSource,
    budget::{BudgetLedger, DelegationLimits},
    valid_id,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceAdmission {
    Open,
    Paused,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationGroup {
    pub group_id: String,
    pub root_conversation_id: String,
    pub actor_id: String,
    pub device_id: String,
    pub source: DelegationSource,
    pub source_epoch: u64,
    pub source_admission: SourceAdmission,
    pub parent_input_revision: u64,
    pub parent_control_revision: u64,
    pub parent_active: bool,
    pub limits: DelegationLimits,
    pub budget: BudgetLedger,
    pub version: u64,
}

impl DelegationGroup {
    pub fn validate(&self) -> Result<(), &'static str> {
        self.source.validate()?;
        self.limits.validate()?;
        if !valid_id(&self.group_id)
            || !valid_id(&self.root_conversation_id)
            || self.actor_id.is_empty()
            || self.source_epoch == 0
            || self.parent_input_revision == 0
            || self.parent_control_revision == 0
            || self.version == 0
        {
            return Err("invalid delegation group");
        }
        Ok(())
    }

    /// Whether the main conversation's planning at these revisions still
    /// works under this open source.
    pub fn can_interpret(&self, parent_input_revision: u64, parent_control_revision: u64) -> bool {
        self.parent_active
            && self.source_admission == SourceAdmission::Open
            && self.parent_input_revision == parent_input_revision
            && self.parent_control_revision == parent_control_revision
    }

    /// Whether the main conversation may still assign tasks under this source.
    pub fn admits_tasks(&self) -> bool {
        self.source_admission == SourceAdmission::Open && self.parent_active
    }

    /// Changes source admission and epoch together.
    pub fn set_source_admission(
        &mut self,
        admission: SourceAdmission,
    ) -> Result<u64, &'static str> {
        if self.source_admission == SourceAdmission::Closed {
            return Err("closed delegation source cannot resume");
        }
        if admission == self.source_admission {
            return Ok(self.source_epoch);
        }
        if admission == SourceAdmission::Paused
            && !matches!(
                self.source,
                DelegationSource::Goal { .. } | DelegationSource::IssueWork { .. }
            )
        {
            return Err("this delegated source cannot be paused");
        }
        self.source_epoch = self
            .source_epoch
            .checked_add(1)
            .ok_or("delegation source epoch exhausted")?;
        self.version = self
            .version
            .checked_add(1)
            .ok_or("delegation group version exhausted")?;
        self.source_admission = admission;
        Ok(self.source_epoch)
    }

    /// A main-only stop: the main conversation stops assigning under this
    /// source, while its subagents continue.
    pub fn stop_parent(&mut self) -> Result<(), &'static str> {
        if !self.parent_active {
            return Ok(());
        }
        self.version = self
            .version
            .checked_add(1)
            .ok_or("delegation group version exhausted")?;
        self.parent_active = false;
        Ok(())
    }

    /// Only an explicit owner goal resume can reactivate main planning.
    pub fn resume_parent(
        &mut self,
        input_revision: u64,
        control_revision: u64,
    ) -> Result<(), &'static str> {
        if !matches!(self.source, DelegationSource::Goal { .. })
            || self.source_admission != SourceAdmission::Open
            || input_revision != self.parent_input_revision
            || control_revision < self.parent_control_revision
        {
            return Err("invalid main goal resume");
        }
        if self.parent_active && self.parent_control_revision == control_revision {
            return Ok(());
        }
        self.version = self
            .version
            .checked_add(1)
            .ok_or("delegation group version exhausted")?;
        self.parent_active = true;
        self.parent_control_revision = control_revision;
        self.validate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(source: DelegationSource) -> DelegationGroup {
        DelegationGroup {
            group_id: "group".into(),
            root_conversation_id: "root".into(),
            actor_id: "1".into(),
            device_id: "device".into(),
            source,
            source_epoch: 1,
            source_admission: SourceAdmission::Open,
            parent_input_revision: 1,
            parent_control_revision: 1,
            parent_active: true,
            limits: DelegationLimits {
                total: crate::subagent::budget::Allowance {
                    model_calls: 160,
                    tool_calls: 200,
                    tokens: None,
                },
                max_context_tokens: crate::MIN_MODEL_CONTEXT_TOKENS as u64,
            },
            budget: Default::default(),
            version: 1,
        }
    }

    #[test]
    fn only_goals_and_issue_work_pause_and_a_closed_source_stays_closed() {
        let mut input = group(DelegationSource::UserInput { input_revision: 1 });
        assert!(input.admits_tasks());
        assert!(input.set_source_admission(SourceAdmission::Paused).is_err());
        assert_eq!(input.set_source_admission(SourceAdmission::Closed), Ok(2));
        assert!(!input.admits_tasks());
        assert!(input.set_source_admission(SourceAdmission::Open).is_err());
        let mut goal = group(DelegationSource::Goal {
            goal_id: "goal".into(),
        });
        assert_eq!(goal.set_source_admission(SourceAdmission::Paused), Ok(2));
        assert!(!goal.admits_tasks());
        assert_eq!(goal.set_source_admission(SourceAdmission::Open), Ok(3));
    }

    #[test]
    fn a_main_only_stop_ends_assignment_until_an_owner_goal_resume() {
        let mut goal = group(DelegationSource::Goal {
            goal_id: "goal".into(),
        });
        goal.stop_parent().unwrap();
        assert!(!goal.admits_tasks());
        assert!(goal.resume_parent(2, 2).is_err());
        goal.resume_parent(1, 2).unwrap();
        assert!(goal.admits_tasks());
        let mut input = group(DelegationSource::UserInput { input_revision: 1 });
        input.stop_parent().unwrap();
        assert!(input.resume_parent(1, 2).is_err());
    }
}
