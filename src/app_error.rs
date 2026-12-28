use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Toml(#[from] toml::de::Error),

    #[error(transparent)]
    Smu(#[from] cyan_skillfish_governor_smu::SmuError),

    #[error(transparent)]
    TryRecv(#[from] std::sync::mpsc::TryRecvError),

    #[error("{0}")]
    Message(String),
}

pub type Result<T> = std::result::Result<T, AppError>;

impl From<&str> for AppError {
    fn from(value: &str) -> Self {
        Self::Message(value.to_string())
    }
}

impl From<String> for AppError {
    fn from(value: String) -> Self {
        Self::Message(value)
    }
}

/// Collect errors from independent results into one error, without dropping any of them.
///
/// Callers must compute every input before calling this so each cleanup step runs
/// even when an earlier one failed.
pub fn combine_results(results: impl IntoIterator<Item = Result<()>>) -> Result<()> {
    let messages: Vec<String> = results
        .into_iter()
        .filter_map(Result::err)
        .map(|err| err.to_string())
        .collect();
    if messages.is_empty() {
        Ok(())
    } else {
        Err(AppError::from(messages.join("; ")))
    }
}

/// Keep an existing error as the cause while still reporting a follow-up cleanup failure.
pub fn with_cleanup_error(primary: AppError, cleanup: Result<()>) -> AppError {
    match cleanup {
        Ok(()) => primary,
        Err(cleanup_err) => AppError::from(format!(
            "{primary}; cleanup after error also failed: {cleanup_err}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combine_results_is_ok_when_all_succeed() {
        assert!(combine_results([Ok(()), Ok(()), Ok(())]).is_ok());
    }

    #[test]
    fn combine_results_reports_every_failure() {
        let err = combine_results([
            Err(AppError::from("first failed")),
            Ok(()),
            Err(AppError::from("third failed")),
        ])
        .unwrap_err();
        assert_eq!(err.to_string(), "first failed; third failed");
    }

    #[test]
    fn with_cleanup_error_keeps_primary_when_cleanup_succeeds() {
        let err = with_cleanup_error(AppError::from("loop failed"), Ok(()));
        assert_eq!(err.to_string(), "loop failed");
    }

    #[test]
    fn with_cleanup_error_includes_cleanup_failure() {
        let err = with_cleanup_error(
            AppError::from("loop failed"),
            Err(AppError::from("unforce failed")),
        );
        assert_eq!(
            err.to_string(),
            "loop failed; cleanup after error also failed: unforce failed"
        );
    }
}
