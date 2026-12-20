//! Generate the plugin contracts these models declare from their BPDL declarations.

fn main() {
    bcode_bpdl_build::generate("bpdl/composer.bpdl", "composer.rs");
}
