//! A command's arguments as owned strings, from literals or strings alike: the one helper for it.

/// `items` as owned strings, in order.
pub fn strings<I: IntoIterator<Item = S>, S: AsRef<str>>(items: I) -> Vec<String> {
    items.into_iter().map(|s| s.as_ref().to_string()).collect()
}
