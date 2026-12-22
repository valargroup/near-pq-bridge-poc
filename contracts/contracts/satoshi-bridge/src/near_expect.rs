//! `expect` that panics through `env::panic_str`, so the message survives the
//! immediate-abort panic strategy the wasm is built with. Same as
//! `omni_utils::near_expect`, which needs near-sdk 5.28.1; that release
//! declares host functions `extern "C-unwind"`, which immediate-abort cannot
//! compile for the NEAR VM.

pub trait NearExpect<T> {
    fn near_expect(self, msg: impl AsRef<str>) -> T;
}

impl<T> NearExpect<T> for Option<T> {
    fn near_expect(self, msg: impl AsRef<str>) -> T {
        self.unwrap_or_else(|| near_sdk::env::panic_str(msg.as_ref()))
    }
}

impl<T, E: core::fmt::Debug> NearExpect<T> for Result<T, E> {
    fn near_expect(self, msg: impl AsRef<str>) -> T {
        self.unwrap_or_else(|err| near_sdk::env::panic_str(&format!("{}: {:?}", msg.as_ref(), err)))
    }
}
