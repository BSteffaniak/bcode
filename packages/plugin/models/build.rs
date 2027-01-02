//! Generate the plugin contracts these models declare from their BPDL declarations.

fn main() {
    bcode_bpdl_build::generate("bpdl/activation.bpdl", "activation.rs");
    bcode_bpdl_build::generate("bpdl/composer.bpdl", "composer.rs");
    bcode_bpdl_build::generate(
        "bpdl/interaction-controller.bpdl",
        "interaction_controller.rs",
    );
    bcode_bpdl_build::generate("bpdl/plugin-notification.bpdl", "plugin_notification.rs");
    bcode_bpdl_build::generate("bpdl/tui-visual.bpdl", "tui_visual.rs");
    bcode_bpdl_build::generate("bpdl/tui-visual-adapter.bpdl", "tui_visual_adapter.rs");
}
