use super::Activity;
use objc2::{
    rc::{Retained, autoreleasepool},
    runtime::NSObject,
};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};

pub(super) struct Token(Retained<NSObject>);

#[cfg(test)]
thread_local! {
    static ACTIVE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Activity {
    fn options(self) -> NSActivityOptions {
        match self {
            Self::BackgroundAgent | Self::PermissionReview => {
                NSActivityOptions::NSActivityBackground
            }
            Self::UserAgent | Self::Video | Self::Audio => {
                NSActivityOptions::NSActivityUserInitiatedAllowingIdleSystemSleep
            }
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::UserAgent => "Processing a user agent request",
            Self::BackgroundAgent => "Processing an automatic agent task",
            Self::PermissionReview => "Reviewing an agent action",
            Self::Video => "Streaming remote desktop video",
            Self::Audio => "Streaming remote desktop audio",
        }
    }
}

impl Token {
    pub(super) fn begin(activity: Activity) -> Self {
        autoreleasepool(|_| {
            let reason = NSString::from_str(activity.reason());
            // SAFETY: A valid option set and a nonempty reason are passed synchronously.
            let token = Self(unsafe {
                NSProcessInfo::processInfo()
                    .beginActivityWithOptions_reason(activity.options(), &reason)
            });
            #[cfg(test)]
            ACTIVE.set(ACTIVE.get() + 1);
            token
        })
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            // SAFETY: This guard exclusively owns its begin token and ends it exactly once.
            unsafe { NSProcessInfo::processInfo().endActivity(&self.0) }
            #[cfg(test)]
            ACTIVE.set(ACTIVE.get() - 1);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pending_cancellation_and_overlapping_activities_release_their_own_tokens() {
        use std::task::{Context, Waker};
        let mut cx = Context::from_waker(Waker::noop());
        let mut job = Box::pin(async {
            let _activity = Activity::UserAgent.begin();
            std::future::pending::<()>().await;
        });
        assert_eq!(ACTIVE.get(), 0);
        for _ in 0..3 {
            assert!(job.as_mut().poll(&mut cx).is_pending());
            assert_eq!(ACTIVE.get(), 1);
        }
        let review = Activity::PermissionReview.begin();
        assert_eq!(ACTIVE.get(), 2);
        drop(job);
        assert_eq!(ACTIVE.get(), 1);
        drop(review);
        let fail = || -> Result<(), ()> {
            let _guard = Activity::BackgroundAgent.begin();
            Err(())
        };
        assert!(fail().is_err());
        assert_eq!(ACTIVE.get(), 0);
        let video = Activity::Video.begin();
        let audio = Activity::Audio.begin();
        let next_video = Activity::Video.begin();
        assert_eq!(ACTIVE.get(), 3);
        drop(video);
        assert_eq!(ACTIVE.get(), 2);
        drop(audio);
        drop(next_video);
        assert_eq!(ACTIVE.get(), 0);
    }

    #[test]
    fn options_allow_idle_sleep() {
        for kind in [
            Activity::Video,
            Activity::Audio,
            Activity::UserAgent,
            Activity::BackgroundAgent,
            Activity::PermissionReview,
        ] {
            let options = kind.options();
            assert!(!options.intersects(
                NSActivityOptions::NSActivityIdleSystemSleepDisabled
                    | NSActivityOptions::NSActivityIdleDisplaySleepDisabled
                    | NSActivityOptions::NSActivityLatencyCritical
            ));
            assert_eq!(
                options == NSActivityOptions::NSActivityBackground,
                matches!(kind, Activity::BackgroundAgent | Activity::PermissionReview)
            );
            assert!(!kind.reason().is_empty());
        }
    }
}
