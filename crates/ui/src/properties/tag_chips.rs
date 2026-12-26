//! Expanded Properties keeps pins in sidebar order, ahead of the remaining
//! categories. A suggestion keeps its confidence and its own menu even
//! when the same tag is pinned.
use super::{Context, Shell, Theme, div, sized};
use crate::sizes::TextSizes;
use gpui::prelude::*;
use skwir_core::tag_categories as categories;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Kind {
    Manual,
    Ai(Option<f64>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Tag<'a> {
    name: &'a str,
    kind: Kind,
}

#[derive(Debug, PartialEq)]
enum Group {
    Pinned,
    Plain,
    Category(Option<&'static str>),
}

/// Bucket once, retaining file order within each category. No headings
/// when the remaining tags have no categories.
fn groups<'a>(
    tags: impl Iterator<Item = (&'a str, Kind)>,
    rank: impl Fn(&str) -> Option<usize>,
    category: impl Fn(&str) -> Option<&'static str>,
) -> Vec<(Group, Vec<Tag<'a>>)> {
    let mut pins = Vec::new();
    let mut buckets = std::collections::BTreeMap::new();
    for (name, kind) in tags {
        let tag = Tag { name, kind };
        if let Some(at) = rank(name) {
            pins.push((at, tag));
        } else {
            let cat = category(name);
            let key = (cat.map_or(usize::MAX, categories::category_rank), cat);
            buckets.entry(key).or_insert_with(Vec::new).push(tag);
        }
    }
    let mut result = Vec::new();
    if !pins.is_empty() {
        pins.sort_by_key(|(at, _)| *at);
        result.push((
            Group::Pinned,
            pins.into_iter().map(|(_, tag)| tag).collect(),
        ));
    }
    let grouped = buckets.keys().any(|(_, cat)| cat.is_some());
    for ((_, cat), tags) in buckets {
        result.push((
            if grouped {
                Group::Category(cat)
            } else {
                Group::Plain
            },
            tags,
        ));
    }
    result
}

pub(super) fn render<'a>(
    shell: &Shell,
    tags: impl Iterator<Item = (&'a str, Kind)>,
    given: &[(String, usize)],
    theme: &Theme,
    cx: &mut Context<Shell>,
) -> gpui::Div {
    let groups = groups(tags, |tag| shell.tag_pins.rank(tag), categories::category);
    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .gap_2()
        .children(groups.into_iter().map(|(group, tags)| {
            let count = tags.len();
            let pinned = group == Group::Pinned;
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
    let (id, facet, value, score) = match tag.kind {
        Kind::Manual => ("detail-tag", "tag", tag.name.to_owned(), None),
        Kind::Ai(score) => ("detail-ai-tag", "also", format!("ai:{}", tag.name), score),
    };
    let ai = matches!(tag.kind, Kind::Ai(_));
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
    fn pins_precede_categories_once_and_unpin_restores_the_file_order() {
        let items = [
            "general:rain",
            "artist:ink",
            "general:sky",
            "street",
            "general:snow",
        ];
        let category = categories::Categories::default();
        let tmp = tempfile::tempdir().unwrap();
        let app = skwir_core::App::new(skwir_core::app::AppConfig::ephemeral(tmp.path())).unwrap();
        let render = |pins: &[&str]| {
            app.settings.set(
                skwir_core::metadata::TAG_PINNED_SETTING,
                toml::Value::try_from(pins).unwrap(),
            );
            let pins = crate::tags::TagPins::read(&app);
            groups(
                items.into_iter().map(|name| (name, Kind::Manual)),
                |name| pins.rank(name),
                |name| category.of(name),
            )
            .into_iter()
            .map(|(group, tags)| {
                (
                    group,
                    tags.into_iter().map(|tag| tag.name).collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>()
        };
        assert_eq!(
            render(&["GENERAL:SKY", "artist:ink"]),
            [
                (Group::Pinned, vec!["general:sky", "artist:ink"]),
                (
                    Group::Category(Some("general")),
                    vec!["general:rain", "general:snow"]
                ),
                (Group::Category(None), vec!["street"]),
            ]
        );
        assert_eq!(
            render(&[]),
            [
                (Group::Category(Some("artist")), vec!["artist:ink"]),
                (
                    Group::Category(Some("general")),
                    vec!["general:rain", "general:sky", "general:snow"]
                ),
                (Group::Category(None), vec!["street"]),
            ]
        );
    }

    #[test]
    fn ungrouped_suggestions_keep_their_scores_and_need_no_empty_headings() {
        let items = [("rain", Kind::Ai(None)), ("sky", Kind::Ai(Some(0.95)))];
        let result = groups(
            items.into_iter(),
            |tag| (tag == "sky").then_some(0),
            |_| None,
        );
        assert_eq!(
            result,
            [
                (
                    Group::Pinned,
                    vec![Tag {
                        name: "sky",
                        kind: Kind::Ai(Some(0.95))
                    }]
                ),
                (
                    Group::Plain,
                    vec![Tag {
                        name: "rain",
                        kind: Kind::Ai(None)
                    }]
                ),
            ]
        );
        let all = groups(items.into_iter(), |_| Some(0), |_| Some("general"));
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].0, Group::Pinned);
    }
}
