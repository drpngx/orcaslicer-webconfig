load("@crate_index//:defs.bzl", "aliases", "all_crate_deps")
load("@rules_rust//rust:defs.bzl", "rust_binary", "rust_library", "rust_test")
load("//:version.bzl", "WEBCONFIG_VERSION")

exports_files(["Cargo.toml"])

rust_library(
    name = "server_lib",
    srcs = ["src/lib.rs"],
    aliases = aliases(),
    compile_data = [
        "//:local_slicer_config.json",
        "//:static/index.html",
    ],
    crate_name = "server",
    edition = "2021",
    version = WEBCONFIG_VERSION,
    proc_macro_deps = all_crate_deps(
        proc_macro = True,
    ),
    visibility = ["//visibility:public"],
    deps = all_crate_deps(
        normal = True,
    ),
)

rust_binary(
    name = "server",
    srcs = ["src/main.rs"],
    aliases = aliases(),
    compile_data = [
        "//:local_slicer_config.json",
        "//:static/index.html",
    ],
    data = select({
        "//:opt": [
            "//:app_wasm",
            "//:app_wasm_opt",
            "//:app_wasm_opt_br",
            "//:local_slicer_config.json",
            "//:static_files",
        ],
        "//conditions:default": [
            "//:app_wasm",
            "//:local_slicer_config.json",
            "//:static_files",
        ],
    }),
    edition = "2021",
    version = WEBCONFIG_VERSION,
    proc_macro_deps = all_crate_deps(
        proc_macro = True,
    ),
    deps = all_crate_deps(
        normal = True,
    ) + [
        ":server_lib",
    ],
)

rust_test(
    name = "server_test",
    crate = ":server_lib",
    compile_data = [
        "//:local_slicer_config.json",
        "//:static/index.html",
    ],
    proc_macro_deps = all_crate_deps(
        proc_macro = True,
    ),
    deps = all_crate_deps(
        normal = True,
    ),
)
