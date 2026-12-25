//! Generate the example service contract from its BPDL declaration.

fn main() {
    bcode_bpdl_build::generate("bpdl/hello.bpdl", "hello.rs");
}
