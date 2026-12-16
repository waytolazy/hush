mod app;
mod bench;
mod bookmarkbar;
mod ext;
mod favicon;
mod import;
mod privacy;
mod search;
mod store;
mod tab;
mod tabstrip;
mod ui;
mod urlbar;
mod urlutil;
mod window;

fn main() {
    bench::mark_start();
    app::run();
}
