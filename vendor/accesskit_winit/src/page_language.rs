// SPDX-License-Identifier: Apache-2.0
// Wathaeq addition. Slint maps accessible-id to author_id and text to Label.
use accesskit::{Node, Role};

pub(crate) fn apply(node: &mut Node) {
    if node.role() != Role::Label || node.language().is_some() {
        return;
    }
    match node
        .author_id()
        .and_then(|id| id.strip_prefix("wathaeq-line-"))
    {
        Some(id) if id.starts_with("ar-") => node.set_language("ar"),
        Some(id) if id.starts_with("en-") => node.set_language("en"),
        _ => {}
    }
}
