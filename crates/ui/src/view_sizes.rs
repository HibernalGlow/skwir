//! File-size choices for the built-in UI owner. Both hosts register the
//! same menu contributions. Their selected state belongs to each window.
use skwir_core::{App, command::Invocation, registry::MenuItem, words, words::Words};

use crate::{
    shell::Shell,
    toolbar::{Button, MenuPart},
    view::Zooms,
    views::{board, grid, list, swimlanes},
};

const GRID_MENU: &str = "view_options:grid_sizes";

pub(crate) fn register(app: &App) {
    for size in [32_u32, 48, 64, 96, grid::DEFAULT_ZOOM] {
        app.registry.menus.add(
            crate::commands::OWNER,
            MenuItem::new(
                GRID_MENU,
                pixels(size),
                "",
                size as i32,
                Invocation::with_args("ui.zoom", &serde_json::json!({ "size": size })),
            ),
        );
    }
}

fn pixels(size: u32) -> Words {
    words!(
        view_sizes_pixels = "{ $size }\u{a0}px",
        size = size,
        note = "Side length of the picture or icon in the current file view, in pixels."
    )
}

fn presets(shell: &Shell) -> Option<MenuPart> {
    let mut items = shell.app.registry.menus.all();
    items.retain(|item| item.menu == GRID_MENU && &*item.command.name == "ui.zoom");
    items.sort_by_key(|item| item.order);
    let buttons: Vec<_> = items
        .into_iter()
        .filter_map(|item| {
            let size = u32::try_from(item.command.args.get("size")?.as_u64()?).ok()?;
            grid::ZOOMS.contains(&size).then(|| {
                Button::new(format!("grid-size-{size}"), "", item.title, "ui.zoom")
                    .args(item.command.args)
                    .label(Words::as_written(size.to_string()))
                    .active(shell.zoom == size)
                    .segment()
            })
        })
        .collect();
    (!buttons.is_empty())
        .then(|| MenuPart::Choice(words!(view_sizes_presets = "Presets").say().into(), buttons))
}

/// Display the actual picture size, including the active swimlane style.
/// The map and Usage have their own scale and level semantics.
fn current(shell: &Shell, zooms: Zooms) -> Option<(Words, bool, bool)> {
    let (steps, at, picture): (&[u32], _, _) = match zooms {
        Zooms::Tiles => (&grid::ZOOMS, shell.zoom, shell.zoom),
        Zooms::Rows => (&list::ROW_ZOOMS, shell.row_zoom, shell.row_zoom),
        Zooms::Board => (&board::ZOOMS, shell.board_zoom, shell.board_zoom),
        Zooms::Swimlanes => {
            let metrics = swimlanes::CardMetrics::for_style(
                shell.prefs.swimlanes_card_style,
                shell.swimlanes_zoom,
                crate::sizes::Scale::ONE,
            );
            (
                &swimlanes::SWIMLANES_ZOOMS,
                shell.swimlanes_zoom,
                metrics.pic_size as u32,
            )
        }
        Zooms::Levels | Zooms::Own | Zooms::Nothing => return None,
    };
    Some((pixels(picture), at > steps[0], at < steps[steps.len() - 1]))
}

pub(crate) fn append(shell: &Shell, parts: &mut Vec<MenuPart>) {
    // Only where the view sizes something (`PaneView::zooms`): smaller, as
    // it was, larger, the keys in the tooltips.
    let zooms = shell.view_zooms();
    if zooms != Zooms::Nothing {
        let levels = zooms == Zooms::Levels;
        // The tooltips of larger, smaller and as it was: Usage's map
        // draws levels, the other views a size.
        let [larger, smaller, reset] = if levels {
            [
                words!(
                    address_more_levels = "More levels (or Ctrl and the wheel)",
                    note = "A button of the View menu, in Usage: its map draws more levels of folders."
                ),
                words!(
                    address_fewer_levels = "Fewer levels (or Ctrl and the wheel)",
                    note = "A button of the View menu, in Usage: its map draws fewer levels of folders."
                ),
                words!(address_default_levels = "Default levels"),
            ]
        } else {
            [
                words!(
                    address_larger = "Larger (or Ctrl and the wheel)",
                    note = "A button of the View menu: draw the files larger."
                ),
                words!(
                    address_smaller = "Smaller (or Ctrl and the wheel)",
                    note = "A button of the View menu: draw the files smaller."
                ),
                words!(address_default_size = "Default size"),
            ]
        };
        let current = current(shell, zooms);
        let size = [
            ("out", "minus", None, smaller),
            (
                "reset",
                "",
                Some(words!(
                    address_zoom_default = "Default",
                    note = "The middle button of the View menu's size: back to the size it had."
                )),
                reset,
            ),
            ("in", "plus", None, larger),
        ]
        .into_iter()
        .map(|(dir, icon, label, tip)| {
            let enabled = match (dir, &current) {
                ("out", Some((_, smaller, _))) => *smaller,
                ("in", Some((_, _, larger))) => *larger,
                _ => true,
            };
            let button = Button::new(format!("zoom-{dir}"), icon, tip, "ui.zoom")
                .enabled(enabled)
                .args(serde_json::json!({"dir": dir}))
                .segment();
            match label {
                Some(label) => button.label(label),
                None => button,
            }
        })
        .collect();
        let name = if let Some((pixels, _, _)) = current {
            pixels
        } else if levels {
            words!(
                address_levels = "Levels",
                note = "The View menu's row of Usage's map: how many levels of folders it draws."
            )
        } else {
            words!(
                address_size = "Size",
                note = "The View menu's row of how large the files are drawn."
            )
        };
        parts.push(MenuPart::Choice(name.say().into(), size));
        if zooms == Zooms::Tiles {
            parts.extend(presets(shell));
        }
        parts.push(MenuPart::Line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn presets_and_pins_use_the_registered_window_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let app = App::new(skwir_core::app::AppConfig::ephemeral(tmp.path())).unwrap();
        crate::commands::declare_all(&app);
        let mut sizes = Vec::new();
        for item in app
            .registry
            .menus
            .all()
            .iter()
            .filter(|i| i.menu == GRID_MENU)
        {
            app.commands.check(&item.command).unwrap();
            sizes.push(item.command.args["size"].as_u64().unwrap() as u32);
        }
        sizes.sort_unstable();
        assert_eq!(sizes, [32, 48, 64, 96, 128]);
        assert!(sizes.iter().all(|size| grid::ZOOMS.contains(size)));
        for pin in [true, false] {
            app.commands
                .check(&Invocation::with_args(
                    "ui.layout",
                    &serde_json::json!({
                        "sidebar_pinned": pin, "preview_pinned": !pin, "preview": "right"
                    }),
                ))
                .unwrap();
        }
    }
}
