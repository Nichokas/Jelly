//! What every suite needs: a Jelly server on temporary media, an HTTP client that checks the
//! OpenAPI contract, strict JSON values, WebSockets, fake providers and generated media.

mod contract;
#[cfg(test)]
mod contract_tests;
mod fake;
pub mod http;
mod json;
pub mod media;
mod process;
pub mod providers;
mod schema;
mod server;
mod socket;
pub mod upstream;
mod util;

pub use contract::{Key, contract};
pub use fake::{Fake, Reply, Request as FakeRequest, converse};
pub use http::{Connection, Headers, Response, fetch};
pub use json::{Json, Map};
pub use process::Process;
pub use schema::Validator;
pub use server::{CLOSED_ADDRESS, Client, Launch, Server, jelly_binary, login, sign_in};
pub use socket::{Event, Listener, Socket};
pub use util::*;
