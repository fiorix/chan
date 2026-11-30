//! Android foreground-barrier policy, independent of JNI dispatch.

pub(crate) fn resume_completed(outcome: Result<chan_mobile::ResumeOutcome, String>) -> bool {
    matches!(
        outcome,
        Ok(chan_mobile::ResumeOutcome::Complete | chan_mobile::ResumeOutcome::RecoveryFailed(_))
    )
}

#[cfg(test)]
mod tests {
    use super::resume_completed;
    use chan_mobile::ResumeOutcome;

    #[test]
    fn recovery_failure_releases_auth_but_superseded_resume_does_not() {
        assert!(resume_completed(Ok(ResumeOutcome::Complete)));
        assert!(resume_completed(Ok(ResumeOutcome::RecoveryFailed(
            "one gateway is unavailable".into()
        ))));
        assert!(!resume_completed(Ok(ResumeOutcome::Superseded)));
        assert!(!resume_completed(Err("mobile state unavailable".into())));
    }
}
