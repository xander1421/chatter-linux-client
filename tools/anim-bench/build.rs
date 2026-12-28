fn main() {
    println!("cargo:rerun-if-changed=ui/anim_bench.slint");
    println!("cargo:rerun-if-changed=../../ui/components/glass_surface.slint");
    println!("cargo:rerun-if-changed=../../ui/components/glass_motion.slint");
    println!("cargo:rerun-if-changed=../../ui/components/popup_surface.slint");
    println!("cargo:rerun-if-changed=../../ui/components/modal_container.slint");
    println!("cargo:rerun-if-changed=../../ui/components/unified_search.slint");
    println!("cargo:rerun-if-changed=../../ui/components/emoji_picker.slint");
    println!("cargo:rerun-if-changed=../../ui/components/mobile_bottom_nav.slint");
    println!("cargo:rerun-if-changed=../../ui/sidebar/create_menu.slint");
    slint_build::compile("ui/anim_bench.slint").expect("compile anim_bench.slint");
}
