//! Generate the shell analysis wire types from their BPDL declaration.

fn main() {
    bcode_bpdl_build::generate(
        "bpdl/shell-command-analysis.bpdl",
        "shell_command_analysis.rs",
    );
}
