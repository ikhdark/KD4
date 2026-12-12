#![allow(clippy::disallowed_names)]

use crate::{extract::Request, response::Response, serve};

mod test_client;
pub use self::test_client::*;


#[allow(dead_code)]
pub(crate) struct NotSendSync(*const ());
