use forma_text::Document;

/// A checkout may contain LF or CRLF fixtures. Direct language APIs receive
/// the same normalized snapshot that the editor passes to the worker.
pub fn normalized(raw: &[u8]) -> String {
    Document::from_bytes(raw)
        .expect("valid editor fixture")
        .text()
}
