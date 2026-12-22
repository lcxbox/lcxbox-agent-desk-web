//! Finite process activities owned by the future or media thread doing the work.
#[cfg(target_os = "macos")]
mod macos;

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum Activity {
    UserAgent,
    BackgroundAgent,
    PermissionReview,
    Video,
    Audio,
}

impl Activity {
    pub fn agent(user_initiated: bool) -> Self {
        if user_initiated {
            Self::UserAgent
        } else {
            Self::BackgroundAgent
        }
    }

    pub fn begin(self) -> ActivityGuard {
        ActivityGuard {
            #[cfg(target_os = "macos")]
            _token: macos::Token::begin(self),
        }
    }
}

#[must_use = "keep the activity alive for the duration of the work"]
pub struct ActivityGuard {
    #[cfg(target_os = "macos")]
    _token: macos::Token,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_origin_and_overlapping_activities() {
        assert_eq!(Activity::agent(false), Activity::BackgroundAgent);
        assert_eq!(Activity::agent(true), Activity::UserAgent);
        let _outer = Activity::UserAgent.begin();
        let _review = Activity::PermissionReview.begin();
        let _video = Activity::Video.begin();
        let _audio = Activity::Audio.begin();
    }
}
