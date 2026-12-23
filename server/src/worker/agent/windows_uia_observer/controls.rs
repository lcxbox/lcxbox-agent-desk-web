//! Native numeric and expansion patterns keep their own value and verification semantics.
use super::{
    AgentError, IUIAutomationElement, IUIAutomationExpandCollapsePattern,
    IUIAutomationRangeValuePattern, LocatedElement, PreparedAction, UiSemanticActionKind,
    guarded_control_read, unsupported,
};
use desk_agent_protocol::computer_use::{UiExpansionState, UiRangeValue};
use windows::Win32::UI::Accessibility::{
    ExpandCollapseState_Collapsed, ExpandCollapseState_Expanded, ExpandCollapseState_LeafNode,
    ExpandCollapseState_PartiallyExpanded, UIA_ExpandCollapsePatternId, UIA_RangeValuePatternId,
};

pub(super) fn range_pattern(
    element: &IUIAutomationElement,
) -> Option<IUIAutomationRangeValuePattern> {
    unsafe { element.GetCurrentPatternAs(UIA_RangeValuePatternId) }.ok()
}

fn expansion_pattern(element: &IUIAutomationElement) -> Option<IUIAutomationExpandCollapsePattern> {
    unsafe { element.GetCurrentPatternAs(UIA_ExpandCollapsePatternId) }.ok()
}

fn valid_range(range: UiRangeValue) -> Option<UiRangeValue> {
    let meaningful = |n: &f64| n.is_finite() && *n > 0.0;
    (range.minimum.is_finite()
        && range.maximum.is_finite()
        && (range.minimum..=range.maximum).contains(&range.value))
    .then_some(UiRangeValue {
        small_change: range.small_change.filter(meaningful),
        large_change: range.large_change.filter(meaningful),
        ..range
    })
}

fn read_range(pattern: &IUIAutomationRangeValuePattern) -> Option<UiRangeValue> {
    unsafe {
        valid_range(UiRangeValue {
            value: pattern.CurrentValue().ok()?,
            minimum: pattern.CurrentMinimum().ok()?,
            maximum: pattern.CurrentMaximum().ok()?,
            read_only: pattern.CurrentIsReadOnly().ok()?.as_bool(),
            small_change: pattern.CurrentSmallChange().ok(),
            large_change: pattern.CurrentLargeChange().ok(),
        })
    }
}

pub(super) fn expansion(pattern: &IUIAutomationExpandCollapsePattern) -> Option<UiExpansionState> {
    let state = unsafe { pattern.CurrentExpandCollapseState() }.ok()?;
    if state == ExpandCollapseState_Collapsed {
        Some(UiExpansionState::Collapsed)
    } else if state == ExpandCollapseState_Expanded {
        Some(UiExpansionState::Expanded)
    } else if state == ExpandCollapseState_PartiallyExpanded {
        Some(UiExpansionState::PartiallyExpanded)
    } else if state == ExpandCollapseState_LeafNode {
        Some(UiExpansionState::Leaf)
    } else {
        None
    }
}

fn value_action(
    has_range: bool,
    range: Option<UiRangeValue>,
    text_writable: bool,
) -> Option<UiSemanticActionKind> {
    if has_range {
        range
            .filter(|r| !r.read_only)
            .map(|_| UiSemanticActionKind::SetRangeValue)
    } else {
        text_writable.then_some(UiSemanticActionKind::SetValue)
    }
}

pub(super) fn observe(
    element: &IUIAutomationElement,
    text_writable: bool,
    actions: &mut Vec<UiSemanticActionKind>,
) -> (Option<UiRangeValue>, Option<UiExpansionState>) {
    let pattern = range_pattern(element);
    let range = pattern.as_ref().and_then(read_range);
    actions.extend(value_action(pattern.is_some(), range, text_writable));
    let state = expansion_pattern(element).as_ref().and_then(expansion);
    if state.is_some_and(|s| s != UiExpansionState::Leaf) {
        actions.push(UiSemanticActionKind::SetExpanded);
    }
    (range, state)
}

fn allows_value(range: UiRangeValue, target: f64) -> bool {
    !range.read_only && (range.minimum..=range.maximum).contains(&target)
}

pub(super) fn prepare_range(
    target: &LocatedElement,
    value: f64,
) -> Result<PreparedAction, AgentError> {
    let pattern = range_pattern(&target.element)
        .ok_or_else(|| unsupported("the UI Automation control does not expose a numeric range"))?;
    if !guarded_control_read(target, || read_range(&pattern))?
        .is_some_and(|r| allows_value(r, value))
    {
        return Err(unsupported(
            "the numeric control is read-only, unavailable or outside its current range; inspect it again",
        ));
    }
    Ok(PreparedAction::SetRangeValue(pattern, value))
}

pub(super) fn prepare_expansion(
    target: &LocatedElement,
    desired: bool,
) -> Result<PreparedAction, AgentError> {
    let pattern = expansion_pattern(&target.element)
        .ok_or_else(|| unsupported("the UI Automation control does not support expansion"))?;
    let satisfied =
        guarded_control_read(target, || expansion_matches(expansion(&pattern)?, desired))?
            .ok_or_else(|| unsupported("the control is a leaf or has no known expansion state"))?;
    Ok(if satisfied {
        PreparedAction::AlreadySatisfied
    } else {
        PreparedAction::SetExpanded(pattern, desired)
    })
}

pub(super) fn expansion_matches(state: UiExpansionState, desired: bool) -> Option<bool> {
    match state {
        UiExpansionState::Expanded => Some(desired),
        UiExpansionState::Collapsed => Some(!desired),
        UiExpansionState::PartiallyExpanded => Some(false),
        UiExpansionState::Leaf => None,
    }
}

pub(super) fn range_matches(actual: f64, expected: f64) -> Option<bool> {
    actual.is_finite().then_some(actual == expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    const RANGE: UiRangeValue = UiRangeValue {
        minimum: -10.0,
        maximum: 100.0,
        value: 37.5,
        read_only: false,
        small_change: Some(0.0),
        large_change: Some(10.0),
    };

    #[test]
    fn native_range_has_exclusive_write_authority() {
        let range = valid_range(RANGE).unwrap();
        assert_eq!(range.small_change, None);
        assert_eq!(range.large_change, Some(10.0));
        assert_eq!(
            value_action(false, None, true),
            Some(UiSemanticActionKind::SetValue)
        );
        for text in [true, false] {
            assert_eq!(
                value_action(true, Some(range), text),
                Some(UiSemanticActionKind::SetRangeValue)
            );
            assert_eq!(value_action(true, None, text), None);
            let readonly = UiRangeValue {
                read_only: true,
                ..range
            };
            assert_eq!(value_action(true, Some(readonly), text), None);
            assert!(!allows_value(readonly, 50.0));
        }
        for value in [-10.0, 0.0, 0.5, 100.0] {
            assert!(allows_value(range, value));
        }
        for value in [f64::INFINITY, f64::NAN, -10.1, 101.0] {
            assert!(!allows_value(range, value));
            assert!(valid_range(UiRangeValue { value, ..range }).is_none());
        }
        assert!(
            valid_range(UiRangeValue {
                minimum: 101.0,
                ..range
            })
            .is_none()
        );
        assert!(
            valid_range(UiRangeValue {
                minimum: f64::NEG_INFINITY,
                ..range
            })
            .is_none()
        );
        assert!(
            valid_range(UiRangeValue {
                maximum: f64::INFINITY,
                ..range
            })
            .is_none()
        );
        assert_eq!(
            valid_range(UiRangeValue {
                large_change: Some(f64::NAN),
                ..range
            })
            .unwrap()
            .large_change,
            None
        );
    }

    #[test]
    fn readback_rejects_snapping_adjacent_values_and_partial_expansion() {
        assert_eq!(range_matches(37.5, 37.5), Some(true));
        assert_eq!(range_matches(38.0, 37.5), Some(false));
        assert_eq!(range_matches(37.5_f64.next_up(), 37.5), Some(false));
        assert_eq!(range_matches(f64::NAN, 37.5), None);
        for desired in [false, true] {
            assert_eq!(expansion_matches(UiExpansionState::Leaf, desired), None);
            assert_eq!(
                expansion_matches(UiExpansionState::PartiallyExpanded, desired),
                Some(false)
            );
            assert_eq!(
                expansion_matches(UiExpansionState::Expanded, desired),
                Some(desired)
            );
            assert_eq!(
                expansion_matches(UiExpansionState::Collapsed, desired),
                Some(!desired)
            );
        }
    }
}
