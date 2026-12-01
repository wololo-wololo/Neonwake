//! Minimal JSON formatting shared by the project's reports.

pub fn quote(text: &str) -> String {
    // Dropping unsafe characters keeps the JSON valid without escaping.
    let safe = |c: &char| matches!(c, ' '..='~') && !matches!(c, '"' | '\\');
    format!("\"{}\"", text.chars().filter(safe).collect::<String>())
}

pub fn list<T>(items: impl IntoIterator<Item = T>, format: impl Fn(T) -> String) -> String {
    let items: Vec<_> = items.into_iter().map(format).collect();
    format!("[{}]", items.join(","))
}

pub fn optional<T>(value: Option<T>, format: impl Fn(T) -> String) -> String {
    value.map_or_else(|| "null".to_owned(), format)
}
