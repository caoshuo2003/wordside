//! What `parser.rs` leaves out about each meaning: the fixed phrase it explains, if any
//! (`set light to something`), and which group of meanings it is in (Cambridge's guide-word
//! groups, such as light's FLAME). Read beside the parser, from the same page, so the parser
//! and its JSON stay exactly as they are (AGENTS.md: 解析只搬不改; maintainer's choice,
//! 2026-11-25). The list follows the parser's: one item per `.def-block.ddef_block`, in page order.
use dom_query::{Document, NodeId, NodeRef};
use serde_json::{json, Value};

/// The phrase and group of each meaning, or None when the page doesn't line up with what the
/// parser read (`count` meanings), so nothing is shown that may belong to another meaning.
pub fn read(html: &str, count: usize) -> Option<Value> {
    let doc = Document::from(html);
    let blocks = doc.select(".def-block.ddef_block");
    if blocks.length() != count {
        return None;
    }
    let mut groups: Vec<NodeId> = Vec::new();
    let mut senses = Vec::with_capacity(count);
    for block in blocks.nodes() {
        let (phrase, labels) = closest(block, "phrase-block")
            .map(|phrase| {
                let head = dom_query::Selection::from(phrase);
                let title = head.select(".phrase-title").text();
                // Its labels, such as `[ plural ]` or `informal`: without them `limits` under
                // limit reads as a stray word (maintainer, 2026-11-26). Not the ones of a
                // variant in brackets, `(US run in place)`.
                let labels: Vec<String> = head
                    .select(".phrase-info .dgc, .phrase-info .dusage, .phrase-info .dregion")
                    .nodes()
                    .iter()
                    .filter(|label| {
                        !label
                            .ancestors_it(None)
                            .take_while(|n| !n.has_class("phrase-block"))
                            .any(|n| n.has_class("dvar"))
                    })
                    .map(|label| tidy(&label.text()))
                    .filter(|label| !label.is_empty())
                    .collect();
                (tidy(&title), labels)
            })
            .unwrap_or_default();
        // A meaning outside any sense group is a group of its own.
        let group = match closest(block, "dsense") {
            Some(sense) => match groups.iter().position(|id| *id == sense.id) {
                Some(found) => found,
                None => {
                    groups.push(sense.id);
                    groups.len() - 1
                }
            },
            None => {
                groups.push(block.id);
                groups.len() - 1
            }
        };
        senses.push(json!({"phrase": phrase, "labels": labels, "group": group}));
    }
    Some(Value::Array(senses))
}

fn tidy(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn closest<'a>(node: &NodeRef<'a>, class: &str) -> Option<NodeRef<'a>> {
    node.ancestors_it(None).find(|n| n.has_class(class))
}

#[cfg(test)]
mod tests {
    use super::*;

    // A made-up page in Cambridge's shape (no real page in the repository): two groups, the
    // second with a fixed phrase after its meaning, then a group that is only a phrase.
    const PAGE: &str = r#"<html><body>
      <div class="pr entry-body__el">
        <div class="pr dsense"><div class="sense-body dsense_b">
          <div class="def-block ddef_block"><div class="def ddef_d db">brightness</div></div>
          <div class="def-block ddef_block"><div class="def ddef_d db">a lamp</div></div>
        </div></div>
        <div class="pr dsense"><div class="sense-body dsense_b">
          <div class="def-block ddef_block"><div class="def ddef_d db">a flame</div></div>
          <div class="pr phrase-block dphrase-block"><div class="phrase-head dphrase_h">
            <span class="phrase-title dphrase-title"><b>set light to
              <span class="obj dobj">something</span></b></span>
            <span class="phrase-info dphrase-info"><span class="lab dlab"><span class="region dregion">UK</span></span>
              <span class="var dvar">(<span class="lab dlab"><span class="region dregion">US</span></span>
              <span class="v dv">set fire to</span>)</span></span></div>
            <div class="phrase-body dphrase_b">
              <div class="def-block ddef_block"><div class="def ddef_d db">to make it burn</div></div>
            </div></div>
        </div></div>
        <div class="pr dsense"><div class="sense-body dsense_b">
          <div class="pr phrase-block dphrase-block"><span class="phrase-title">run for office</span>
            <span class="phrase-info dphrase-info"><span class="gram dgram"><a>[ <span class="gc dgc">plural</span> ]</a></span>
              <span class="lab dlab"><span class="usage dusage">old-fashioned</span> <span class="usage dusage">informal</span></span></span>
            <div class="def-block ddef_block"><div class="def ddef_d db">to try to be elected</div></div>
          </div>
        </div></div>
        <div class="def-block ddef_block"><div class="def ddef_d db">outside any group</div></div>
      </div></body></html>"#;

    // Catches: labels lost, labels of a bracketed variant shown as the phrase's own, and
    // labels put on meanings that aren't phrases.
    #[test]
    fn a_phrase_keeps_its_own_labels_only() {
        let senses = read(PAGE, 6).unwrap();
        let labels = |index: usize| -> Vec<String> {
            senses[index]["labels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|label| label.as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(labels(3), ["UK"], "not the variant's US");
        assert_eq!(labels(4), ["plural", "old-fashioned", "informal"]);
        assert!(labels(0).is_empty());
    }

    // Catches: phrases attached to the wrong meaning, titles with the page's line breaks,
    // and meanings of one group read as separate groups (or the reverse).
    #[test]
    fn each_meaning_gets_its_phrase_and_group_in_page_order() {
        let senses = read(PAGE, 6).unwrap();
        let pairs: Vec<(String, u64)> = senses
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                (
                    s["phrase"].as_str().unwrap().to_owned(),
                    s["group"].as_u64().unwrap(),
                )
            })
            .collect();
        let expected = [
            ("", 0),
            ("", 0),
            ("", 1),
            ("set light to something", 1),
            ("run for office", 2),
            ("", 3),
        ];
        assert_eq!(
            pairs,
            expected
                .iter()
                .map(|(p, g)| (p.to_string(), *g))
                .collect::<Vec<_>>()
        );
    }

    // Catches: showing phrases from a page the parser read differently.
    #[test]
    fn a_page_that_does_not_line_up_gives_nothing() {
        assert!(read(PAGE, 5).is_none());
        assert!(read("<html></html>", 1).is_none());
    }
}
