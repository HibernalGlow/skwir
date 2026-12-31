//! Expanded Properties groups each tag row by category, including the
//! dedicated Pinned Tags row. Input order is preserved inside each category.
use super::{Context, Shell, TagKind, Theme, div, sized};
use crate::sizes::TextSizes;
use gpui::prelude::*;
use skwir_core::tag_categories as categories;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Tag<'a> {
    name: &'a str,
    kind: TagKind,
}

#[derive(Debug, PartialEq)]
enum Group {
    Plain,
    Category(Option<&'static str>),
}

/// Bucket once, retaining input order within each category. No headings
/// when the row has no categorized tags.
fn groups<'a>(
    tags: impl Iterator<Item = (&'a str, TagKind)>,
    category: impl Fn(&str) -> Option<&'static str>,
) -> Vec<(Group, Vec<Tag<'a>>)> {
    let mut buckets = std::collections::BTreeMap::new();
    for (name, kind) in tags {
        let cat = category(name);
        let key = (cat.map_or(usize::MAX, categories::category_rank), cat);
        buckets
            .entry(key)
            .or_insert_with(Vec::new)
            .push(Tag { name, kind });
    }
    let grouped = buckets.keys().any(|(_, cat)| cat.is_some());
    buckets
        .into_iter()
        .map(|((_, cat), tags)| {
            (
                if grouped {
                    Group::Category(cat)
                } else {
                    Group::Plain
                },
                tags,
            )
        })
        .collect()
}

pub(super) fn render<'a>(
    shell: &Shell,
    tags: impl Iterator<Item = (&'a str, TagKind)>,
    given: &[(String, usize)],
    pinned: bool,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> gpui::Div {
    let groups = groups(tags, categories::category);
    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .gap_2()
        .children(groups.into_iter().map(|(group, tags)| {
            let count = tags.len();
            let chips = div()
                .flex()
                .flex_wrap()
                .items_start()
                .w_full()
                .min_w_0()
                .gap_1()
                .children(tags.into_iter().map(|tag| {
                    let color = shell.tag_colors.of_given(tag.name, given);
                    chip(shell, tag, color, pinned, theme, cx)
                }));
            let Group::Category(cat) = group else {
                return chips;
            };
            let (dot, heading) = match cat {
                Some(c) => (
                    theme.tag(categories::category_color_index(c)),
                    categories::display_name(c),
                ),
                None => (theme.text_muted, categories::uncategorized_name()),
            };
            div()
                .flex()
                .flex_col()
                .w_full()
                .min_w_0()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(sized(5.))
                        .text_small()
                        .text_color(theme.text_muted)
                        .child(div().size(gpui::px(6.)).rounded_full().bg(dot).flex_none())
                        .child(format!("{heading} ({count})")),
                )
                .child(chips)
        }))
}

fn chip(
    shell: &Shell,
    tag: Tag<'_>,
    color: usize,
    pinned: bool,
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> gpui::Stateful<gpui::Div> {
    let (id, facet, value, score) = match (pinned, tag.kind) {
        (true, TagKind::Manual) => ("detail-pinned-tag", "tag", tag.name.to_owned(), None),
        (true, TagKind::Ai(score)) => (
            "detail-pinned-ai-tag",
            "also",
            format!("ai:{}", tag.name),
            score,
        ),
        (false, TagKind::Manual) => ("detail-tag", "tag", tag.name.to_owned(), None),
        (false, TagKind::Ai(score)) => ("detail-ai-tag", "also", format!("ai:{}", tag.name), score),
    };
    let ai = matches!(tag.kind, TagKind::Ai(_));
    let args = serde_json::json!({ "facet": facet, "value": value, "pane": shell.pane });
    let refines = shell.runs_here("query.refine", &args);
    let name = tag.name.to_owned();
    let tip = gpui::SharedString::from(crate::tags::whole(&name));
    crate::tags::detail_chip(&name, color, pinned, ai, score, theme)
        .id(crate::elements::known_by(id, &name))
        .tooltip(move |_, cx| crate::toolbar::tooltip(tip.clone(), cx))
        .when(ai || refines, |d| {
            d.on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    if ai {
                        this.open_ai_tag_menu(&name, true, event.position, window, cx);
                    } else {
                        this.open_tag_menu(&name, true, event.position, window, cx);
                    }
                }),
            )
        })
        .when(refines, |d| {
            d.cursor_pointer()
                .hover(gpui::Styled::underline)
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.run("query.refine", args.clone(), window, cx);
                }))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories_preserve_input_order_including_pinned_ai_scores() {
        let category = categories::Categories::default();
        let items = [
            ("general:sky", TagKind::Ai(Some(0.95))),
            ("artist:ink", TagKind::Manual),
            ("general:rain", TagKind::Manual),
            ("street", TagKind::Manual),
            ("general:snow", TagKind::Ai(None)),
        ];
        let grouped = groups(items.into_iter(), |name| category.of(name));
        assert_eq!(
            grouped,
            [
                (
                    Group::Category(Some("artist")),
                    vec![Tag {
                        name: "artist:ink",
                        kind: TagKind::Manual,
                    }],
                ),
                (
                    Group::Category(Some("general")),
                    vec![
                        Tag {
                            name: "general:sky",
                            kind: TagKind::Ai(Some(0.95)),
                        },
                        Tag {
                            name: "general:rain",
                            kind: TagKind::Manual,
                        },
                        Tag {
                            name: "general:snow",
                            kind: TagKind::Ai(None),
                        },
                    ],
                ),
                (
                    Group::Category(None),
                    vec![Tag {
                        name: "street",
                        kind: TagKind::Manual,
                    }],
                ),
            ]
        );
    }

    #[test]
    fn uncategorized_tags_stay_plain_with_scores_and_no_empty_headings() {
        let items = [
            ("sky", TagKind::Ai(Some(0.95))),
            ("rain", TagKind::Ai(None)),
        ];
        let result = groups(items.into_iter(), |_| None);
        assert_eq!(
            result,
            [(
                Group::Plain,
                vec![
                    Tag {
                        name: "sky",
                        kind: TagKind::Ai(Some(0.95)),
                    },
                    Tag {
                        name: "rain",
                        kind: TagKind::Ai(None),
                    },
                ],
            )]
        );
    }
}
