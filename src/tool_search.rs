//! Rank a deferred tool's name, description and parameter documentation with BM25.
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

fn terms(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut lower = false;
    for c in text.chars() {
        if (!c.is_alphanumeric() || lower && c.is_uppercase()) && !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        if c.is_alphanumeric() {
            word.extend(c.to_lowercase());
        }
        lower = c.is_lowercase();
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}
fn schema_text(schema: &Value, out: &mut String) {
    if let Some(description) = schema["description"].as_str() {
        out.push(' ');
        out.push_str(description);
    }
    for (name, child) in schema["properties"].as_object().into_iter().flatten() {
        out.push(' ');
        out.push_str(name);
        schema_text(child, out);
    }
    if let Some(items) = schema.get("items") {
        schema_text(items, out);
    }
    for variant in ["anyOf", "allOf", "oneOf"] {
        for child in schema[variant].as_array().into_iter().flatten() {
            schema_text(child, out);
        }
    }
}
pub fn rank<'a>(
    query: &str,
    candidates: impl Iterator<Item = (&'a str, &'a Value)>,
    limit: usize,
) -> Vec<String> {
    let query_terms = terms(query).into_iter().collect::<BTreeSet<_>>();
    let mut documents = Vec::new();
    for (name, definition) in candidates {
        let f = &definition["function"];
        let mut text = f["description"].as_str().unwrap_or_default().to_owned();
        schema_text(&f["parameters"], &mut text);
        let words = terms(&text);
        let len = words.len();
        let mut counts = BTreeMap::new();
        for word in words {
            *counts.entry(word).or_insert(0usize) += 1;
        }
        let names = terms(name).into_iter().collect::<BTreeSet<_>>();
        documents.push((name, names, counts, len));
    }
    if documents.is_empty() {
        return Vec::new();
    }
    let num = documents.len() as f64;
    let avg = (documents.iter().map(|d| d.3).sum::<usize>() as f64 / num).max(1.0);
    let mut weights = Vec::new();
    for term in &query_terms {
        let freq = documents
            .iter()
            .filter(|(_, names, counts, _)| names.contains(term) || counts.contains_key(term))
            .count() as f64;
        weights.push((term, (1.0 + (num - freq + 0.5) / (freq + 0.5)).ln()));
    }
    let mut results = Vec::new();
    for (name, names, counts, len) in documents {
        let mut score = 0.0;
        let mut covered = 0;
        for (term, weight) in &weights {
            let tf = *counts.get(*term).unwrap_or(&0) as f64;
            if tf == 0.0 && !names.contains(*term) {
                continue;
            }
            covered += 1;
            let norm = 1.2 * (0.25 + 0.75 * len as f64 / avg);
            score +=
                weight * (if names.contains(*term) { 3.0 } else { 0.0 } + 2.2 * tf / (tf + norm));
        }
        if covered > 0 {
            let exact = name.eq_ignore_ascii_case(query.trim())
                || name
                    .rsplit("__")
                    .next()
                    .is_some_and(|n| n.eq_ignore_ascii_case(query.trim()));
            results.push((exact, covered, score, name));
        }
    }
    results.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(b.1.cmp(&a.1))
            .then(b.2.total_cmp(&a.2))
            .then(a.3.cmp(b.3))
    });
    results
        .into_iter()
        .take(limit)
        .map(|(_, _, _, n)| n.to_owned())
        .collect()
}
