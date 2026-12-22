fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("ui/app.slint should compile");
    winresource::WindowsResource::new().set_icon("../assets/pc-control.ico").compile().expect("the icon should compile");
}
