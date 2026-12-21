//! Read-back verification stays bound to the original application and object.
use super::*;
use native_ui_identity::check_mutation;

pub(super) async fn confirm_identity(
    bus: &Bus,
    object: &Object,
    pid: u32,
    executable: &str,
    fingerprint: &str,
) -> Result<()> {
    bus.unchanged().await?;
    if locate(bus, pid, executable, fingerprint).await? != *object {
        return Err(error("AT-SPI target changed during action"));
    }
    Ok(())
}

pub(super) async fn revalidate_target(
    bus: &Bus,
    object: &Object,
    pid: u32,
    executable: &str,
    fingerprint: &str,
    action: &UiSemanticAction,
) -> Result<Vec<u32>> {
    confirm_identity(bus, object, pid, executable, fingerprint).await?;
    check_mutation()?;
    let states = validate(bus, object, action).await?;
    check_mutation()?;
    Ok(states)
}

pub(super) async fn read_back(
    bus: &Bus,
    object: &Object,
    action: &UiSemanticAction,
) -> Result<Option<bool>> {
    // A formerly editable control may have become protected during submission.
    let Ok(states) = validate(bus, object, action).await else {
        return Ok(None);
    };
    check_mutation()?;
    match action {
        UiSemanticAction::Toggle { desired } => Ok(checked(&states).map(|value| value == *desired)),
        UiSemanticAction::Focus => Ok((states.len() >= 2).then(|| state(&states, 12))),
        UiSemanticAction::Select => Ok((states.len() >= 2).then(|| state(&states, 23))),
        UiSemanticAction::SetValue { value } => read_text(bus, object, value).await,
        UiSemanticAction::Invoke | UiSemanticAction::Scroll { .. } => unreachable!(),
    }
}

async fn text_proxy<'a>(bus: &'a Bus, object: &'a Object) -> zbus::Result<Proxy<'a>> {
    zbus::proxy::Builder::new(&bus.connection)
        .destination(object.0.as_str())?
        .path(object.1.as_str())?
        .interface("org.a11y.atspi.Text")?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
}

async fn read_text(bus: &Bus, object: &Object, expected: &str) -> Result<Option<bool>> {
    let Ok(proxy) = text_proxy(bus, object).await else {
        return Ok(None);
    };
    check_mutation()?;
    let Ok(count) = proxy.get_property::<i32>("CharacterCount").await else {
        return Ok(None);
    };
    if count < 0 {
        return Ok(None);
    }
    let limit = expected.chars().count() as i32 + 1;
    // Recheck the role after the property round trip and before reading text.
    let Ok(accessible) = bus.proxy(object).await else {
        return Ok(None);
    };
    check_mutation()?;
    let Ok(role) = accessible.call::<_, _, String>("GetRoleName", &()).await else {
        return Ok(None);
    };
    if matches!(role.as_str(), "" | "unknown" | "invalid" | "password text") {
        return Ok(None);
    }
    check_mutation()?;
    let text = proxy.call::<_, _, String>("GetText", &(0i32, limit)).await;
    check_mutation()?;
    Ok(text
        .ok()
        .and_then(|text| text_matches(expected, &text, count, limit)))
}

fn text_matches(expected: &str, text: &str, count: i32, limit: i32) -> Option<bool> {
    // The count is in Unicode scalar values. A provider may silently truncate
    // GetText, including at the end of a prefix equal to the expected value.
    let supplied = text.chars().count() as i32;
    (supplied == count.min(limit)).then_some(text == expected)
}

pub(super) async fn verify_readback(
    before: impl Future<Output = Result<()>>,
    observation: impl Future<Output = Result<Option<bool>>>,
    after: impl Future<Output = Result<()>>,
) -> Result<Option<bool>> {
    check_mutation()?;
    before.await?;
    check_mutation()?;
    let observed = observation.await?;
    check_mutation()?;
    after.await?;
    check_mutation()?;
    Ok(observed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn target_change_discards_matches_mismatches_and_unknown_states() {
        for state in [Some(true), Some(false), None] {
            let result = verify_readback(async { Ok(()) }, async { Ok(state) }, async {
                Err(error("application owner changed after read-back"))
            })
            .await;
            assert!(result.is_err());
        }
    }

    #[tokio::test]
    async fn stale_targets_are_not_read_and_missing_properties_stay_unknown() {
        use std::cell::Cell;
        let read = Cell::new(false);
        let result = verify_readback(
            async { Err(error("target changed")) },
            async {
                read.set(true);
                Ok(Some(true))
            },
            async { Ok(()) },
        )
        .await;
        assert!(result.is_err());
        assert!(!read.get());
        for state in [Some(true), Some(false), None] {
            let verified = verify_readback(async { Ok(()) }, async { Ok(state) }, async { Ok(()) })
                .await
                .unwrap();
            assert_eq!(verified, state);
        }
    }

    #[test]
    fn character_count_requires_the_complete_bounded_prefix() {
        for (expected, text, count, result) in [
            ("", "", 0, Some(true)),
            ("", "", 1, None),
            ("abc", "abc", 4, None),
            ("abc", "abc", 2, None),
            ("abc", "abcd", 20, Some(false)),
            ("abc", "abcdef", 6, None),
            ("abc", "", 0, Some(false)),
            (" 中文😀 ", " 中文😀 ", 5, Some(true)),
            ("é", "e\u{301}", 2, Some(false)),
        ] {
            let limit = expected.chars().count() as i32 + 1;
            assert_eq!(text_matches(expected, text, count, limit), result);
        }
    }
}
