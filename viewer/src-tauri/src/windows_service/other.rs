//! There is no sign-in service outside Windows.

use super::{setup::{exit, helper_task, Installed, Order}, HelperError};
use std::ffi::OsString;

const ONLY_WINDOWS: &str = "The sign-in service is only available on Windows.";

pub(crate) enum Joining {}

impl Joining {
    pub(crate) fn finish(self, _order: &Order) -> Result<(), HelperError> { match self {} }
}

fn unavailable<T>() -> Result<T, HelperError> { Err(HelperError::Failed(ONLY_WINDOWS.into())) }

pub(crate) fn installed() -> Result<Option<Installed>, String> { Ok(None) }
pub(crate) fn apply(_order: &Order, _approved: impl FnOnce()) -> Result<(), HelperError> { unavailable() }
pub(crate) fn remove() -> Result<(), HelperError> { unavailable() }
pub(crate) fn begin_join() -> Result<Joining, HelperError> { unavailable() }
pub(crate) fn ctrl_alt_del_blocked() -> bool { false }
pub(crate) fn is_service_host() -> bool { false }
pub(crate) fn run_helper(args: &[OsString]) -> Option<i32> { helper_task(args).map(|_| exit::USAGE) }
