mod app;
mod bench;
mod bookmarkbar;
mod cdp;
mod devshot;
mod ext;
mod extnav;
mod favicon;
mod identity;
mod import;
mod nativemsg;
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
