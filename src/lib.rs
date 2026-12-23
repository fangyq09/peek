//! 通用 UI 工具：中文字体加载 + 融入背景的扁平控件
//! 复制到其它项目的 src/ 下即可使用（需要依赖 eframe，字体文件放在 assets/）

use eframe::egui;

// ───────────────────────── 中文字体 ─────────────────────────
// 字体字节由调用方用 include_bytes! 传入，作为默认字体的回退：
//   setup_fonts(&cc.egui_ctx, include_bytes!("../assets/wqy-microhei.ttc"));
pub fn setup_fonts(ctx: &egui::Context, font_bytes: &'static [u8]) {
	let mut fonts = egui::FontDefinitions::default();

	fonts.font_data.insert(
		"cjk".to_owned(),
		egui::FontData::from_static(font_bytes).into(),
	);

	fonts
		.families
		.get_mut(&egui::FontFamily::Proportional)
		.unwrap()
		.push("cjk".to_owned()); // 放在最后，作为西文字体的回退

	fonts
		.families
		.get_mut(&egui::FontFamily::Monospace)
		.unwrap()
		.push("cjk".to_owned());

	// 只含 CJK 字体的字体族：图片上的文字用它预览，保证和 ab_glyph 写进图片的字形一致
	fonts
		.families
		.insert(egui::FontFamily::Name("cjk".into()), vec!["cjk".to_owned()]);

	ctx.set_fonts(fonts);
}

// ───────────────────────── 窗口图标 ─────────────────────────
// 需要项目依赖 image（解码 PNG）。图片字节由调用方用 include_bytes! 传入：
//   ViewportBuilder::default().with_icon(load_icon(include_bytes!("../assets/icon.png")))
pub fn load_icon(png_bytes: &[u8]) -> egui::IconData {
	let img = image::load_from_memory(png_bytes)
		.expect("图标解码失败")
		.into_rgba8();
	let (width, height) = img.dimensions();
	egui::IconData { rgba: img.into_raw(), width, height}
}

// ─────────────────── 扁平控件（融入背景） ───────────────────
// 平时无背景、无边框，文字颜色与普通 label 一致

// 把当前 ui 作用域内的按钮样式改成扁平风格
fn flatten_style(ui: &mut egui::Ui) {
	let label_color = ui.visuals().widgets.noninteractive.fg_stroke.color;
	let widgets = &mut ui.style_mut().visuals.widgets;
	widgets.inactive.weak_bg_fill = egui::Color32::TRANSPARENT;
	widgets.inactive.bg_stroke = egui::Stroke::NONE;
	widgets.inactive.fg_stroke.color = label_color;
}

// 扁平普通按钮
pub fn flat_button(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>) -> egui::Response {
	ui.scope(|ui| {
		flatten_style(ui);
		ui.button(text)
	})
	.inner
}

// 扁平菜单按钮
pub fn flat_menu_button<R>(
	ui: &mut egui::Ui,
	text: impl Into<egui::WidgetText>,
	add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> Option<R> {
	ui.scope(|ui| {
		flatten_style(ui);
		ui.menu_button(text, add_contents).inner
	})
	.inner
}

// 菜单里的单选项：选中项高亮，点击后赋值并关闭菜单
pub fn menu_value<T: PartialEq>(
	ui: &mut egui::Ui,
	current: &mut T,
	value: T,
	text: impl Into<egui::WidgetText>,
) {
	if ui.selectable_label(*current == value, text).clicked() {
		*current = value;
		ui.close();
	}
}
