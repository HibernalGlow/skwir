use gpui::WindowAppearance;
use objc2::{msg_send, rc::Retained, runtime::AnyObject};
use objc2_app_kit::NSAppearance;
use objc2_foundation::NSString;

pub(crate) fn window_appearance_from_native(appearance: Option<&NSAppearance>) -> WindowAppearance {
    let Some(appearance) = appearance else {
        return WindowAppearance::Light;
    };
    unsafe {
        let name: Option<Retained<NSString>> = msg_send![appearance, name];
        let Some(name) = name else {
            return WindowAppearance::Light;
        };
        let name_str = name.to_string();
        if name_str.contains("VibrantDark") {
            WindowAppearance::VibrantDark
        } else if name_str.contains("VibrantLight") {
            WindowAppearance::VibrantLight
        } else if name_str.contains("Dark") {
            WindowAppearance::Dark
        } else if name_str.contains("Aqua") || name_str.contains("Light") {
            WindowAppearance::Light
        } else {
            println!("unknown appearance: {:?}", name_str);
            WindowAppearance::Light
        }
    }
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    pub static NSAppearanceNameAqua: *mut AnyObject;
    pub static NSAppearanceNameDarkAqua: *mut AnyObject;
}
