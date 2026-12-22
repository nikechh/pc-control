fn main() {
    winresource::WindowsResource::new().set_icon("../assets/pc-control.ico").compile().expect("the icon should compile");
}
