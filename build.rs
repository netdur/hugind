fn main() {
    // llama-cpp-ffi handles linking libllama-common and all llama.cpp static libraries directly.
    println!("cargo:rerun-if-changed=build.rs");
}
