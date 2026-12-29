mod autoqueue;
mod gemini;
mod key_probe;
#[cfg(test)]
mod tests;

pub use autoqueue::{generate_search_queries, search_songs};
pub use gemini::{configure_default_model, DEFAULT_GEMINI_MODEL};
pub use key_probe::verify_gemini_api_key;
