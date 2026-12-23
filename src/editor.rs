//! 图片编辑模块：选区、裁剪、撤销
//! 选区使用“视图像素坐标”：当前旋转后的图片外接矩形，左上角为 (0,0)。
//! 因此任意旋转角度下都是所见即所得，缩放和平移也不影响选区。

use eframe::egui;
use egui::{pos2, vec2, Pos2, Rect, Vec2};
use image::{imageops, RgbaImage};
use std::collections::HashMap;

const UNDO_MAX_BYTES: usize = 400 * 1024 * 1024;
const TILE: u32 = 64;

// 撤销记录：整图，或只是被改动的那些小块的原始内容
enum Entry {
	Full(RgbaImage, f32), // (编辑前的像素, 编辑前的旋转角度)
	Patch(Patch),
}

impl Entry {
	fn bytes(&self) -> usize {
		match self {
			Entry::Full(img, _) => img.as_raw().len(),
			Entry::Patch(p) => p.bytes(),
		}
	}
}

#[derive(Default)]
struct Patch {
	tiles: HashMap<(u32, u32), RgbaImage>,
}

impl Patch {
	// 改动 r 之前调用：把还没保存过的小块存下来
	fn save(&mut self, img: &RgbaImage, r: Region) {
		if r.w == 0 || r.h == 0 {
			return;
		}
		for ty in r.y / TILE..=(r.y + r.h - 1) / TILE {
			for tx in r.x / TILE..=(r.x + r.w - 1) / TILE {
				self.tiles.entry((tx, ty)).or_insert_with(|| {
					let (x, y) = (tx * TILE, ty * TILE);
					let (w, h) = (TILE.min(img.width() - x), TILE.min(img.height() - y));
					imageops::crop_imm(img, x, y, w, h).to_image()
				});
			}
		}
	}

	// 某个像素改动前的颜色（它所在的小块必须已经 save 过）
	fn original(&self, x: u32, y: u32) -> image::Rgba<u8> {
		*self.tiles[&(x / TILE, y / TILE)].get_pixel(x % TILE, y % TILE)
	}

	fn bytes(&self) -> usize {
		self.tiles.values().map(|t| t.as_raw().len()).sum()
	}

	// 把原始内容写回，返回被改动区域的外接矩形
	fn restore(&self, img: &mut RgbaImage) -> Option<Region> {
		let mut area = None;
		for (&(tx, ty), tile) in &self.tiles {
			let (x, y) = (tx * TILE, ty * TILE);
			if x + tile.width() > img.width() || y + tile.height() > img.height() {
				continue;
			}
			imageops::replace(img, tile, x as i64, y as i64);
			area = union(area, Some(Region { x, y, w: tile.width(), h: tile.height() }));
		}
		area
	}
}

pub enum Undone {
	Full(RgbaImage, f32),
	Patched(Option<Region>), // 图已经就地恢复，这是需要刷新纹理的区域
}

/// 旋转角度是否等于 0（此时可以直接在原图上编辑，不用先旋转出一份新图）
pub fn is_identity(deg: f32) -> bool {
	let d = deg.rem_euclid(360.0);
	d < 0.01 || d > 359.99
}

#[derive(Clone, Copy, PartialEq)]
pub enum Tool {
	Rect,
	Ellipse,
	Eraser,
	Arrow,
	Line,
	Text,
	Pen,
}
// 吸管取色的目标：画笔颜色，或删除/橡皮擦的填充色
#[derive(Clone, Copy, PartialEq)]
pub enum PickTarget {
	Pen,
	Fill,
}

#[derive(Clone, Copy, PartialEq, Default)]
pub enum BrushShape {
	#[default]
	Square,
	Circle,
}
// 像素区域
#[derive(Clone, Copy)]
pub struct Region {
	pub x: u32,
	pub y: u32,
	pub w: u32,
	pub h: u32,
}

/// 文字工具写进图片用的字体（和界面共用同一份字节，只会被编进程序一次）
pub static FONT_DATA: &[u8] = include_bytes!("../assets/wqy-microhei.ttc");

const GRAB: f32 = 8.0; // 边框的可抓取范围（屏幕点）

#[derive(Clone, Copy)]
enum Drag {
	Move(Vec2), // 按下点相对选区左上角的偏移
	// 固定不动的对边坐标；None 表示这个方向不改变。新建选区时两个都是起点
	Resize(Option<f32>, Option<f32>),
}

#[derive(Clone, Copy)]
enum ArrowGrab {
	Tail, // 抓住起点
	Tip,  // 抓住箭头尖
	Body, // 抓住中间，整体移动
}

struct Arrow {
	a: Pos2, // 起点（视图像素坐标）
	b: Pos2, // 箭头尖
	rotation: f32,
}

struct TextItem {
	pos: Pos2, // 文字框左上角（视图像素坐标）
	text: String,
	rotation: f32,
}

struct Selection {
	rect: Rect, // 视图像素坐标，取整数
	rotation: f32, // 创建选区时的角度，角度变了选区即失效
}

struct PenStroke {
	patch: Patch,  // 改动过的小块的原始内容，同时作为混色的底
	full: bool,    // 这一笔是否已记成整图快照
	mask: Vec<u8>, // 每个像素已被笔迹覆盖的程度
	prev: Pos2,    // 上一个鼠标点
	mid: Pos2,     // 已画到的位置（平滑曲线的终点）
}

pub struct Pen {
	pub width: u32,     // 线宽（图片像素）
	pub color: [u8; 4], // 非预乘 RGBA
}

impl Default for Pen {
	fn default() -> Self {
		Self { width: 3, color: [255, 0, 0, 255] }
	}
}

#[derive(Default)]
pub struct Editor {
	pub tool: Option<Tool>, // None = 浏览模式
	selection: Option<Selection>,
	drag: Option<Drag>,
	locked: bool,    // 锁定尺寸：只能移动，不能拉伸
	input: [u32; 2], // 宽高输入框的值
	history: Vec<Entry>,
	pen: Pen,
	fill_auto: bool,     // 自动取周围背景色
	fill_color: [u8; 4], // 指定的填充值（非预乘 RGBA）
	pub brush_size: u32,               // 橡皮直径（图片像素）
	last: Option<(Pos2, [u8; 4])>,     // 当前笔画：上一点和填充值
	pub brush_shape: BrushShape,
	arrow: Option<Arrow>,
	arrow_grab: Option<ArrowGrab>,
	arrow_last: Pos2, // 整体移动时上一次的鼠标位置（文字框移动也用它）
	text: Option<TextItem>,
	text_drag: bool,    // 正在拖动文字框的圆点
	text_focus: bool,   // 下一帧让输入框获得焦点
	text_commit: bool,  // 输入框按了 Enter，请 main 把文字写进图片
	pub text_size: u32, // 字号（图片像素）
	brush_patch: Patch, // 当前橡皮笔画改动过的小块
	brush_full: bool,   // 这一笔是否已记成整图快照
	pen_stroke: Option<PenStroke>,
	pub picking: Option<PickTarget>, // 正在吸管取色
}

/// 旋转后外接矩形的像素尺寸（算法与 rotated_image 一致）
pub fn view_size(w: u32, h: u32, deg: f32) -> Vec2 {
	let d = deg.rem_euclid(360.0);
	let near = |a: f32| (d - a).abs() < 0.01;
	if near(0.0) || near(180.0) || near(360.0) {
		vec2(w as f32, h as f32)
	} else if near(90.0) || near(270.0) {
		vec2(h as f32, w as f32)
	} else {
		let (sin, cos) = d.to_radians().sin_cos();
		let (w, h) = (w as f32, h as f32);
		vec2(
			(w * cos.abs() + h * sin.abs()).ceil(),
			(w * sin.abs() + h * cos.abs()).ceil(),
		)
	}
}

impl Editor {
	/// 打开新图片时调用：清掉选区和历史，保留当前工具
	pub fn reset(&mut self) {
		self.selection = None;
		self.drag = None;
		self.arrow = None; 
		self.arrow_grab = None;
		self.text = None;
		self.text_drag = false;
		self.text_commit = false;
		self.last = None;
		self.pen_stroke = None;
		self.picking = None;
		self.history.clear();
	}

	pub fn has_edits(&self) -> bool {
		!self.history.is_empty()
	}

	pub fn set_tool(&mut self, tool: Option<Tool>) {
		self.tool = tool;
		self.picking = None;
		self.last = None;
		self.pen_stroke = None;
		let two_point = matches!(tool, Some(Tool::Arrow | Tool::Line)); // 箭头、直线都是两个端点
		if !two_point {
			self.arrow = None;
		}
		if two_point {
			self.selection = None;
		}
		if tool == Some(Tool::Text) {
			self.selection = None;
			if self.text_size == 0 {
				self.text_size = 28;
			}
		} else {
			self.text = None;
			self.text_drag = false;
		}
		if self.brush_size == 0 {
			self.brush_size = 40;
		}
		if matches!(tool, None | Some(Tool::Eraser | Tool::Pen)) {
			self.selection = None;
		}
	}

	/// Esc：先取消选区，再退出编辑工具
	//pub fn cancel(&mut self) {
	//	if self.selection.take().is_none() {
	//		self.tool = None;
	//	}
	//}
		pub fn cancel(&mut self) {
		if self.picking.take().is_some() {
			return; // Esc 先取消吸管
		}
		// 用 | 保证两边都被清掉
		let had = self.selection.take().is_some() | self.arrow.take().is_some() | self.text.take().is_some();
		if !had {
			self.tool = None;
		}
	}

	/// 处理鼠标框选，并画出选区。center 是图片中心的屏幕坐标
	pub fn interact(
		&mut self,
		ui: &egui::Ui,
		resp: &egui::Response,
		center: Pos2,
		zoom: f32,
		size: Vec2,
		rotation: f32,
	) {
		if self.selection.as_ref().is_some_and(|s| s.rotation != rotation) {
			self.selection = None;
		}
		if self.arrow.as_ref().is_some_and(|a| a.rotation != rotation) {
			self.arrow = None;
		}
		if self.text.as_ref().is_some_and(|t| t.rotation != rotation) {
			self.text = None;
		}
		let Some(tool) = self.tool else {
			return;
		};
		if matches!(tool, Tool::Arrow | Tool::Line) {
			self.arrow_interact(ui, resp, center, zoom, size, rotation);
			return;
		}
		if tool == Tool::Text {
			self.text_interact(ui, resp, center, zoom, size, rotation);
			return;
		}
		if matches!(tool, Tool::Eraser | Tool::Pen) {
			return; // 橡皮擦和画笔单独处理
		}

		let origin = center - size * zoom / 2.0;
		let to_view = |p: Pos2| {
			let v = (p - origin) / zoom;
			pos2(v.x.clamp(0.0, size.x).round(), v.y.clamp(0.0, size.y).round())
		};
		let button = egui::PointerButton::Primary;
		let screen = self.selection.as_ref().map(|s| {
			Rect::from_min_max(origin + s.rect.min.to_vec2() * zoom, origin + s.rect.max.to_vec2() * zoom)
		});

		if resp.drag_started_by(button) && self.picking.is_none() {
			// 用按下时的位置判断抓到了哪里（拖动要移动几个像素后才被识别）
			if let Some(p) = ui.input(|i| i.pointer.press_origin()) {
				let v = to_view(p);
				let old = self.selection.as_ref().map(|s| s.rect);
				let hit = screen.and_then(|r| hit_test(r, p, self.locked));
				self.drag = Some(match (hit, old) {
					(Some((None, None)), Some(r)) => Drag::Move((p - origin) / zoom - r.min.to_vec2()),
					(Some((left, top)), Some(r)) => Drag::Resize(
						left.map(|l| if l { r.max.x } else { r.min.x }),
						top.map(|t| if t { r.max.y } else { r.min.y }),
					),
					_ if self.locked => {
						// 锁定尺寸时在框外按下：框移到鼠标处并跟随
						let half = self.locked_size(size) / 2.0;
						self.place(v - half, half * 2.0, size, rotation);
						Drag::Move(half)
					}
					_ => {
						self.selection = Some(Selection { rect: Rect::from_min_max(v, v), rotation });
						Drag::Resize(Some(v.x), Some(v.y))
					}
				});
			}
		}
		if resp.dragged_by(button) && self.picking.is_none() {
			if let (Some(drag), Some(p), Some(s)) =
				(self.drag, resp.interact_pointer_pos(), self.selection.as_mut())
			{
				match drag {
					Drag::Move(grab) => {
						let wh = s.rect.size();
						let min = (p - origin) / zoom - grab;
						self.place(pos2(min.x, min.y), wh, size, rotation);
					}
					Drag::Resize(fx, fy) => {
						let v = to_view(p);
						// 拖过对边时自动翻转
						if let Some(f) = fx {
							(s.rect.min.x, s.rect.max.x) = (f.min(v.x), f.max(v.x));
						}
						if let Some(f) = fy {
							(s.rect.min.y, s.rect.max.y) = (f.min(v.y), f.max(v.y));
						}
					}
				}
			}
		}
		if resp.drag_stopped() {
			self.drag = None;
		}
		if resp.clicked() && self.picking.is_none() {
			if let Some(p) = resp.interact_pointer_pos() {
				if !screen.is_some_and(|r| r.expand(GRAB).contains(p)) {
					if self.locked {
						let wh = self.locked_size(size);
						self.place(to_view(p) - wh / 2.0, wh, size, rotation);
					} else {
						self.selection = None;
					}
				}
			}
		}

		// 鼠标指针提示能做什么
		if let Some(p) = resp.hover_pos() {
			use egui::CursorIcon as C;
			let hit = match self.drag {
				Some(Drag::Move(_)) => Some((None, None)),
				_ => screen.and_then(|r| hit_test(r, p, self.locked)),
			};
			ui.ctx().set_cursor_icon(match hit {
				Some((None, None)) => C::Move,
				Some((Some(_), None)) => C::ResizeHorizontal,
				Some((None, Some(_))) => C::ResizeVertical,
				Some((Some(l), Some(t))) if l == t => C::ResizeNwSe,
				Some(_) => C::ResizeNeSw,
				None => C::Crosshair,
			});
		}

		let Some(region) = self.region() else {
			return;
		};
		let rect = Rect::from_min_size(
			origin + vec2(region.x as f32, region.y as f32) * zoom,
			vec2(region.w as f32, region.h as f32) * zoom,
		);

		let points: Vec<Pos2> = match tool {
			Tool::Rect => vec![
				rect.left_top(),
				rect.right_top(),
				rect.right_bottom(),
				rect.left_bottom(),
			],
			Tool::Ellipse => (0..128)
				.map(|i| {
					let (sin, cos) = (i as f32 / 128.0 * std::f32::consts::TAU).sin_cos();
					rect.center() + vec2(cos * rect.width() / 2.0, sin * rect.height() / 2.0)
				})
				.collect(),
			//Tool::Eraser => return,
			Tool::Eraser | Tool::Arrow | Tool::Line | Tool::Text | Tool::Pen => return,
		};

		let painter = ui.painter_at(resp.rect);
		// 黑底白线，深色和浅色图片上都看得清
		for (width, color) in [(3.0, egui::Color32::BLACK), (1.0_f32, egui::Color32::WHITE)] {
			painter.add(egui::Shape::closed_line(points.clone(), egui::Stroke::new(width, color)));
		}
		if !self.locked {
			// 四角和四边中点的控制块
			for x in [rect.left(), rect.center().x, rect.right()] {
				for y in [rect.top(), rect.center().y, rect.bottom()] {
					if x != rect.center().x || y != rect.center().y {
						let handle = Rect::from_center_size(pos2(x, y), Vec2::splat(7.0));
						painter.rect_filled(handle, 0.0, egui::Color32::BLACK);
						painter.rect_filled(handle.shrink(1.0), 0.0, egui::Color32::WHITE);
					}
				}
			}
		}
		if tool == Tool::Ellipse {
			// 椭圆再画一个细外接框，方便对准控制块
			painter.rect_filled(Rect::from_min_max(rect.left_top(), rect.right_top() + vec2(0.0, 1.0)), 0.0, egui::Color32::GRAY);
			painter.rect_filled(Rect::from_min_max(rect.left_bottom(), rect.right_bottom() + vec2(0.0, 1.0)), 0.0, egui::Color32::GRAY);
			painter.rect_filled(Rect::from_min_max(rect.left_top(), rect.left_bottom() + vec2(1.0, 0.0)), 0.0, egui::Color32::GRAY);
			painter.rect_filled(Rect::from_min_max(rect.right_top(), rect.right_bottom() + vec2(1.0, 0.0)), 0.0, egui::Color32::GRAY);
		}
		painter.text(
			rect.left_top() - vec2(0.0, 4.0),
			egui::Align2::LEFT_BOTTOM,
			format!("{} x {}", region.w, region.h),
			egui::FontId::proportional(13.0),
			egui::Color32::WHITE,
		);
	}

	// 按给定左上角和尺寸放置选区，保证不超出图片
	fn place(&mut self, min: Pos2, wh: Vec2, size: Vec2, rotation: f32) {
		let wh = wh.min(size);
		let min = pos2(
			min.x.clamp(0.0, size.x - wh.x).round(),
			min.y.clamp(0.0, size.y - wh.y).round(),
		);
		self.selection = Some(Selection { rect: Rect::from_min_size(min, wh), rotation });
	}

	fn locked_size(&self, size: Vec2) -> Vec2 {
		vec2(self.input[0] as f32, self.input[1] as f32).min(size)
	}

	/// 状态栏控件：宽高、锁定尺寸
	pub fn options_ui(&mut self, ui: &mut egui::Ui, size: Vec2, rotation: f32) {
		let current = self.selection.as_ref().filter(|s| s.rotation == rotation).map(|s| s.rect);
		if let (Some(r), false) = (current, self.locked) {
			self.input = [r.width() as u32, r.height() as u32];
		}
		let field = |ui: &mut egui::Ui, label: &str, v: &mut u32, range: std::ops::RangeInclusive<u32>| {
			ui.label(label);
			// 输入完成（回车或失去焦点）后才生效
			ui.add(egui::DragValue::new(v).range(range).update_while_editing(false))
				.changed()
		};
		let (max_w, max_h) = (size.x as u32, size.y as u32);

		let mut resized = field(ui, "宽", &mut self.input[0], 0..=max_w);
		resized |= field(ui, "高", &mut self.input[1], 0..=max_h);
		if ui.checkbox(&mut self.locked, "锁定尺寸").changed() && self.locked {
			resized = true;
		}
		if resized && self.input[0] > 0 && self.input[1] > 0 {
			let wh = self.locked_size(size);
			// 已有选区则保持左上角，否则放在图片中央
			let min = current.map_or(((size - wh) / 2.0).to_pos2(), |r| r.min);
			self.place(min, wh, size, rotation);
		}
	}

	/// 当前选区对应的像素区域；太小或没有选区时返回 None
	pub fn region(&self) -> Option<Region> {
		let s = self.selection.as_ref()?;
		let r = s.rect;
		let (x0, y0) = (r.min.x.round() as u32, r.min.y.round() as u32);
		let (x1, y1) = (r.max.x.round() as u32, r.max.y.round() as u32);
		(x1 > x0 && y1 > y0).then(|| Region { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
	}

	/// 裁剪。view 是已按当前角度旋转好的图；before 是编辑前的原像素（用于撤销）
	pub fn crop(&mut self, view: &RgbaImage, before: RgbaImage, rotation: f32) -> Option<(RgbaImage, Region)> {
		let tool = self.tool?;
		let mut r = self.region()?;
		r.w = r.w.min(view.width().saturating_sub(r.x));
		r.h = r.h.min(view.height().saturating_sub(r.y));
		if r.w == 0 || r.h == 0 {
			return None;
		}
		let mut out = imageops::crop_imm(view, r.x, r.y, r.w, r.h).to_image();
		if tool == Tool::Ellipse {
			mask_ellipse(&mut out);
		}

		self.commit(before, rotation);
		Some((out, r))
	}

	fn push(&mut self, entry: Entry) {
		self.history.push(entry);
		let mut total: usize = self.history.iter().map(Entry::bytes).sum();
		while total > UNDO_MAX_BYTES && self.history.len() > 1 {
			total -= self.history.remove(0).bytes();
		}
	}

	fn commit(&mut self, before: RgbaImage, rotation: f32) {
		self.push(Entry::Full(before, rotation));
		self.selection = None;
	}

	/// 撤销一步。小块记录会直接写回 img
	pub fn undo(&mut self, img: &mut RgbaImage) -> Option<Undone> {
		self.selection = None;
		Some(match self.history.pop()? {
			Entry::Full(i, rotation) => Undone::Full(i, rotation),
			Entry::Patch(p) => Undone::Patched(p.restore(img)),
		})
	}
	pub fn ensure_shape_tool(&mut self) {
		if !matches!(self.tool, Some(Tool::Rect | Tool::Ellipse)) {
			self.set_tool(Some(Tool::Rect));
		}
	}
}
impl Editor {
	/// 在选区内侧画框。img 是已旋转好的图
	pub fn draw_frame(&mut self, mut img: RgbaImage, before: RgbaImage, rotation: f32) -> Option<RgbaImage> {
		match self.tool? {
			Tool::Arrow => {
				let ar = self.arrow.take()?;
				stroke_arrow(&mut img, ar.a, ar.b, &self.pen);
			}
			Tool::Line => {
				let ln = self.arrow.take()?;
				stroke_line(&mut img, ln.a, ln.b, &self.pen);
			}
			Tool::Text => {
				if !self.text.as_ref().is_some_and(|t| !t.text.trim().is_empty()) {
					return None;
				}
				let t = self.text.take()?;
				stroke_text(&mut img, t.pos, &t.text, self.text_size.max(1) as f32, self.pen.color);
			}
			tool => {
				let region = self.region()?;
				stroke_shape(&mut img, tool, region, &self.pen);
			}
		}
		self.commit(before, rotation);
		Some(img)
	}

	/// 是否有可以画的形状（矩形或椭圆的选区，或直线、箭头、文字）
	pub fn has_shape(&self) -> bool {
		self.region().is_some()
			|| self.arrow.is_some()
			|| self.text.as_ref().is_some_and(|t| !t.text.trim().is_empty())
	}

	// 画框窗口的形状按钮：矩形、椭圆、直线、箭头、文字（每行三个）
	fn pen_shape_ui(&mut self, ui: &mut egui::Ui) {
		ui.weak("形状");
		let items = [
			(Tool::Rect, "矩形"),
			(Tool::Ellipse, "椭圆"),
			(Tool::Line, "直线"),
			(Tool::Arrow, "箭头"),
			(Tool::Text, "文字"),
		];
		for row in items.chunks(3) {
			ui.horizontal(|ui| {
				let w = (ui.available_width() - 2.0 * ui.spacing().item_spacing.x) / 3.0;
				for &(tool, name) in row {
					let button = egui::Button::selectable(self.tool == Some(tool), name);
					if ui.add_sized([w, 28.0], button).clicked() {
						self.set_tool(Some(tool));
					}
				}
			});
		}
	}
	pub fn shape_ui(&mut self, ui: &mut egui::Ui) {
		ui.weak("形状");
		ui.horizontal(|ui| {
			let w = (ui.available_width() - ui.spacing().item_spacing.x) / 2.0;
			for (tool, name) in [(Tool::Rect, "矩形"), (Tool::Ellipse, "椭圆")] {
				let button = egui::Button::selectable(self.tool == Some(tool), name);
				if ui.add_sized([w, 28.0], button).clicked() {
					self.tool = Some(tool);
				}
			}
		});
	}
	/// 画框参数面板
	pub fn pen_ui(&mut self, ui: &mut egui::Ui) {
		self.pen_shape_ui(ui);
		ui.add_space(6.0);
		self.pen_style_ui(ui);
	}

	/// 线宽和颜色（画框、画笔共用）
	pub fn pen_style_ui(&mut self, ui: &mut egui::Ui) {
		ui.spacing_mut().slider_width = 150.0;
		if self.tool == Some(Tool::Text) {
			ui.weak("字号");
			ui.add(egui::Slider::new(&mut self.text_size, 8..=400).logarithmic(true).suffix(" px"));
		} else {
			ui.weak("线宽");
			ui.add(
				egui::Slider::new(&mut self.pen.width, 1..=200)
					.logarithmic(true) // 小线宽调节更精细
					.suffix(" px"),
			);
		}

		ui.add_space(6.0);
		ui.weak("颜色");
		ui.horizontal(|ui| {
			ui.spacing_mut().item_spacing.x = 7.0;
			const COLORS: [[u8; 3]; 6] = [
				[230, 50, 50],
				[250, 190, 20],
				[40, 180, 90],
				[40, 120, 230],
				[0, 0, 0],
				[255, 255, 255],
			];
			for [r, g, b] in COLORS {
				let (rect, resp) = ui.allocate_exact_size(Vec2::splat(22.0), egui::Sense::click());
				let selected = self.pen.color[..3] == [r, g, b];
				let painter = ui.painter();
				painter.circle_filled(rect.center(), 8.0, egui::Color32::from_rgb(r, g, b));
				// 细灰边保证黑白两色在任何主题下都看得见
				painter.circle_stroke(rect.center(), 8.0, egui::Stroke::new(1.0_f32, egui::Color32::GRAY));
				if selected || resp.hovered() {
					let color = ui.visuals().strong_text_color();
					painter.circle_stroke(rect.center(), 10.5, egui::Stroke::new(1.5_f32, color));
				}
				if resp.clicked() {
					self.pen.color[..3].copy_from_slice(&[r, g, b]); // 保留透明度
				}
			}
			// 自定义颜色和透明度
			ui.color_edit_button_srgba_unmultiplied(&mut self.pen.color);
		});
		self.eyedropper_ui(ui, PickTarget::Pen);
	}
	/// 吸管按钮：点一下进入取色，再点一下取消
	fn eyedropper_ui(&mut self, ui: &mut egui::Ui, target: PickTarget) {
		let active = self.picking == Some(target);
		if ui.add(egui::Button::selectable(active, "吸管取色")).clicked() {
			self.picking = if active { None } else { Some(target) };
		}
		if active {
			ui.weak("点击图片上的任意位置取色，Esc 取消");
		}
	}

	/// 吸管取到颜色后调用
	pub fn set_picked(&mut self, rgba: [u8; 4]) {
		match self.picking.take() {
			Some(PickTarget::Pen) => {
				// 只取 RGB，保留现有透明度（现有为全透明时恢复为不透明）
				let a = if self.pen.color[3] == 0 { 255 } else { self.pen.color[3] };
				self.pen.color = [rgba[0], rgba[1], rgba[2], a];
			}
			Some(PickTarget::Fill) => {
				self.fill_color = rgba; // 连透明度一起取，可以吸出“透明”
				self.fill_auto = false;
			}
			None => {}
		}
	}

	pub fn erase(&mut self, mut img: RgbaImage, before: RgbaImage, rotation: f32) -> Option<RgbaImage> {
		let tool = self.tool?;
		let region = self.region()?;
		let fill = if self.fill_auto { surrounding_color(&img, tool, region) } else { self.fill_color };
		fill_shape(&mut img, tool, region, fill);
		self.commit(before, rotation);
		Some(img)
	}

	pub fn fill_ui(&mut self, ui: &mut egui::Ui) {
		ui.radio_value(&mut self.fill_auto, true, "自动取周围背景色");
		ui.radio_value(&mut self.fill_auto, false, "指定颜色");
		ui.add_enabled_ui(!self.fill_auto, |ui| {
			ui.horizontal(|ui| {
				if ui.button("透明").clicked() {
					self.fill_color = [0, 0, 0, 0];
				}
				if ui.button("白色").clicked() {
					self.fill_color = [255; 4];
				}
				ui.color_edit_button_srgba_unmultiplied(&mut self.fill_color);
			});
			self.eyedropper_ui(ui, PickTarget::Fill);
		});
	}
}
impl Editor {
	fn arrow_interact(
		&mut self,
		ui: &egui::Ui,
		resp: &egui::Response,
		center: Pos2,
		zoom: f32,
		size: Vec2,
		rotation: f32,
	) {
		let origin = center - size * zoom / 2.0;
		let to_screen = |v: Pos2| origin + v.to_vec2() * zoom;
		let to_view = |p: Pos2| {
			let v = (p - origin) / zoom;
			pos2(v.x.clamp(0.0, size.x), v.y.clamp(0.0, size.y))
		};
		let raw = |p: Pos2| ((p - origin) / zoom).to_pos2();
		let button = egui::PointerButton::Primary;
		let body_tol = (self.pen.width as f32 * zoom / 2.0).max(GRAB);
		let grab_at = |arrow: &Option<Arrow>, p: Pos2| -> Option<ArrowGrab> {
			let ar = arrow.as_ref()?;
			let (a, b) = (to_screen(ar.a), to_screen(ar.b));
			if p.distance(a) <= GRAB + 2.0 {
				Some(ArrowGrab::Tail)
			} else if p.distance(b) <= GRAB + 2.0 {
				Some(ArrowGrab::Tip)
			} else if dist_to_segment(p, a, b) <= body_tol {
				Some(ArrowGrab::Body)
			} else {
				None
			}
		};

		if resp.drag_started_by(button) && self.picking.is_none() {
			if let Some(p) = ui.input(|i| i.pointer.press_origin()) {
				self.arrow_grab = Some(match grab_at(&self.arrow, p) {
					Some(g) => {
						self.arrow_last = raw(p);
						g
					}
					None => {
						// 在空白处按下：新建，拖动的是箭头尖
						let v = to_view(p);
						self.arrow = Some(Arrow { a: v, b: v, rotation });
						ArrowGrab::Tip
					}
				});
			}
		}
		if resp.dragged_by(button) && self.picking.is_none() {
			if let (Some(g), Some(p), Some(ar)) =
				(self.arrow_grab, resp.interact_pointer_pos(), self.arrow.as_mut())
			{
				match g {
					ArrowGrab::Tail => ar.a = to_view(p),
					ArrowGrab::Tip => ar.b = to_view(p),
					ArrowGrab::Body => {
						let now = raw(p);
						let d = now - self.arrow_last;
						ar.a += d;
						ar.b += d;
						self.arrow_last = now;
					}
				}
			}
		}
		if resp.drag_stopped() {
			self.arrow_grab = None;
			// 几乎没拖动，当作误操作丢掉
			if self.arrow.as_ref().is_some_and(|ar| ar.a.distance(ar.b) < 3.0) {
				self.arrow = None;
			}
		}
		if resp.clicked() && self.picking.is_none() {
			if let Some(p) = resp.interact_pointer_pos() {
				if grab_at(&self.arrow, p).is_none() {
					self.arrow = None;
				}
			}
		}

		if let Some(p) = resp.hover_pos() {
			use egui::CursorIcon as C;
			ui.ctx().set_cursor_icon(match grab_at(&self.arrow, p) {
				Some(ArrowGrab::Body) => C::Move,
				_ => C::Crosshair,
			});
		}

		// 实时预览
		let Some(ar) = &self.arrow else {
			return;
		};
		let width = self.pen.width as f32;
		let [r, g, b, a] = self.pen.color;
		let fill = egui::Color32::from_rgba_unmultiplied(r, g, b, a);
		let painter = ui.painter_at(resp.rect);
		if self.tool == Some(Tool::Line) {
			let Some(quad) = line_shape(ar.a, ar.b, width) else {
				return;
			};
			let points = quad.iter().map(|&v| to_screen(v)).collect();
			painter.add(egui::Shape::convex_polygon(points, fill, egui::Stroke::NONE));
		} else {
			let Some(shape) = arrow_shape(ar.a, ar.b, width) else {
				return;
			};
			for poly in [&shape.shaft[..], &shape.head[..]] {
				let points = poly.iter().map(|&v| to_screen(v)).collect();
				painter.add(egui::Shape::convex_polygon(points, fill, egui::Stroke::NONE));
			}
		}
		for v in [ar.a, ar.b] {
			painter.circle(to_screen(v), 5.0, egui::Color32::WHITE, egui::Stroke::new(1.5_f32, egui::Color32::BLACK));
		}
	}
}
impl Editor {
	/// 文字输入框正获得焦点、而且还没输入任何内容
	pub fn editing_empty_text(&self, ctx: &egui::Context) -> bool {
		self.text.as_ref().is_some_and(|t| t.text.trim().is_empty())
			&& ctx.memory(|m| m.has_focus(egui::Id::new("text_tool_input")))
	}

	/// main 每帧问一次：输入框是否按了 Enter（要把文字写进图片）
	pub fn take_text_commit(&mut self) -> bool {
		std::mem::take(&mut self.text_commit)
	}

	/// 文字工具：点击图片放文字框并直接输入；Enter 写入图片，Esc 取消；
	/// 再点别处会把文字框挪过去；拖文字框左侧的圆点也可以移动
	fn text_interact(
		&mut self,
		ui: &egui::Ui,
		resp: &egui::Response,
		center: Pos2,
		zoom: f32,
		size: Vec2,
		rotation: f32,
	) {
		let origin = center - size * zoom / 2.0;
		let to_screen = |v: Pos2| origin + v.to_vec2() * zoom;
		let raw = |p: Pos2| ((p - origin) / zoom).to_pos2();
		let to_view = |p: Pos2| {
			let v = (p - origin) / zoom;
			pos2(v.x.clamp(0.0, size.x).round(), v.y.clamp(0.0, size.y).round())
		};
		let font_px = self.text_size.max(1) as f32;
		let button = egui::PointerButton::Primary;
		// 移动用的圆点：文字框左侧中间
		let handle = |t: &TextItem| to_screen(t.pos) + vec2(-10.0, font_px * zoom * 0.6);
		let on_handle =
			|t: &Option<TextItem>, p: Pos2| t.as_ref().is_some_and(|t| p.distance(handle(t)) <= GRAB + 2.0);

		if resp.drag_started_by(button) && self.picking.is_none() {
			if let Some(p) = ui.input(|i| i.pointer.press_origin()) {
				if on_handle(&self.text, p) {
					self.text_drag = true;
					self.arrow_last = raw(p);
				}
			}
		}
		if self.text_drag && resp.dragged_by(button) {
			if let (Some(p), Some(t)) = (resp.interact_pointer_pos(), self.text.as_mut()) {
				let now = raw(p);
				t.pos += now - self.arrow_last;
				self.arrow_last = now;
			}
		}
		if resp.drag_stopped() && self.text_drag {
			self.text_drag = false;
			self.text_focus = true; // 拖动时输入框丢了焦点，松手后接着输入
			if let Some(t) = self.text.as_mut() {
				t.pos = pos2(t.pos.x.round(), t.pos.y.round());
			}
		}
		if resp.clicked() && self.picking.is_none() {
			if let Some(p) = resp.interact_pointer_pos() {
				if !on_handle(&self.text, p) {
					// 点击位置对准文字框左侧的垂直中间
					let v = to_view(p) - vec2(0.0, (font_px / 2.0).round());
					let t = self.text.get_or_insert_with(|| TextItem { pos: v, text: String::new(), rotation });
					t.pos = v;
					self.text_focus = true;
				}
			}
		}
		if let Some(p) = resp.hover_pos() {
			use egui::CursorIcon as C;
			ui.ctx().set_cursor_icon(if on_handle(&self.text, p) { C::Move } else { C::Crosshair });
		}

		let Some(t) = self.text.as_mut() else {
			return;
		};
		let [r, g, b, a] = self.pen.color;
		let color = egui::Color32::from_rgba_unmultiplied(r, g, b, a);
		// 预览用只含 CJK 字体的字体族（见 lib.rs 的 setup_fonts），和写进图片的字形一致
		let font = egui::FontId::new(font_px * zoom, egui::FontFamily::Name("cjk".into()));
		let painter = ui.painter_at(resp.rect);
		let galley = painter.layout_no_wrap(t.text.clone(), font.clone(), color);
		let pos = to_screen(t.pos);
		let width = galley.size().x + font_px * zoom; // 多留一个字的位置，方便继续输入
		let frame = Rect::from_min_size(pos, vec2(width, galley.size().y.max(font_px * zoom)));
		painter.rect_stroke(
			frame.expand(2.0),
			0.0,
			egui::Stroke::new(1.0_f32, egui::Color32::GRAY),
			egui::StrokeKind::Outside,
		);
		painter.circle(handle(&*t), 5.0, egui::Color32::WHITE, egui::Stroke::new(1.5_f32, egui::Color32::BLACK));

		let id = egui::Id::new("text_tool_input");
		let out = egui::Area::new(id.with("area"))
			.order(egui::Order::Foreground)
			.fixed_pos(pos)
			.constrain(false)
			.show(ui.ctx(), |ui| {
				ui.add(
					egui::TextEdit::singleline(&mut t.text)
						.id(id)
						.font(font)
						.text_color(color)
						.frame(false)
						.margin(egui::Margin::ZERO)
						.clip_text(false) // 不裁剪、不横向滚动：输入框按文字实际长度撑开
						.desired_width(width),
				)
			});
		let te = out.inner;
		if self.text_focus {
			te.request_focus();
			self.text_focus = false;
		}
		if te.lost_focus() {
			let (esc, enter) = ui.input(|i| (i.key_pressed(egui::Key::Escape), i.key_pressed(egui::Key::Enter)));
			if esc {
				self.text = None;
			} else if enter {
				if self.text.as_ref().is_some_and(|t| !t.text.trim().is_empty()) {
					self.text_commit = true;
					ui.ctx().request_repaint();
				} else {
					self.text_focus = true; // 还没输入内容，继续留在输入框里
				}
			}
		}
	}
}
impl Editor {
	pub fn stroking(&self) -> bool {
		self.last.is_some()
	}

	/// 开始一笔：记录撤销点，确定填充值。p 是图片像素坐标
	/// full 仅在图片带旋转角度时给出（旋转要写进像素，只能记整图）；角度为 0 时传 None
	pub fn brush_begin(&mut self, img: &RgbaImage, full: Option<(RgbaImage, f32)>, p: Pos2) {
		self.brush_full = full.is_some();
		self.brush_patch = Patch::default();
		match full {
			Some((before, rotation)) => self.commit(before, rotation),
			None => self.selection = None,
		}
		let fill = if self.fill_auto {
			let half = self.brush_size as f32 / 2.0;
			let r = Region {
				x: (p.x - half).max(0.0) as u32,
				y: (p.y - half).max(0.0) as u32,
				w: self.brush_size,
				h: self.brush_size,
			};
			//surrounding_color(img, Tool::Ellipse, r)
			let shape = if self.brush_shape == BrushShape::Circle { Tool::Ellipse } else { Tool::Rect };
			surrounding_color(img, shape, r)
		} else {
			self.fill_color
		};
		self.last = Some((p, fill));
	}

	/// 从上一点擦到 p，返回改动过的区域
	pub fn brush_move(&mut self, img: &mut RgbaImage, p: Pos2) -> Option<Region> {
		let (from, fill) = self.last?;
		self.last = Some((p, fill));
		let radius = self.brush_size as f32 / 2.0;
		let area = Rect::from_two_pos(from, p).expand(radius + 1.0);
		let x0 = area.min.x.floor().max(0.0) as u32;
		let y0 = area.min.y.floor().max(0.0) as u32;
		let x1 = (area.max.x.ceil().max(0.0) as u32).min(img.width());
		let y1 = (area.max.y.ceil().max(0.0) as u32).min(img.height());
		if x1 <= x0 || y1 <= y0 {
			return None;
		}
		if !self.brush_full {
			self.brush_patch.save(img, Region { x: x0, y: y0, w: x1 - x0, h: y1 - y0 });
		}
		let d = p - from;
		for y in y0..y1 {
			for x in x0..x1 {
				let q = pos2(x as f32 + 0.5, y as f32 + 0.5);
				let coverage = match self.brush_shape {
					BrushShape::Circle => {
						// 像素中心到线段的距离
						let t = ((q - from).dot(d) / d.length_sq().max(1e-6)).clamp(0.0, 1.0);
						(radius + 0.5 - q.distance(from + d * t)).clamp(0.0, 1.0)
					}
					BrushShape::Square => {
						if square_hit(q, from, d, radius) { 1.0 } else { 0.0 }
					}
				};
				if coverage > 0.0 {
					mix(img.get_pixel_mut(x, y), fill, coverage);
				}
			}
		}
		Some(Region { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
	}

	pub fn brush_end(&mut self) {
		if self.last.take().is_some() && !self.brush_full && !self.brush_patch.tiles.is_empty() {
			let patch = std::mem::take(&mut self.brush_patch);
			self.push(Entry::Patch(patch));
		}
	}

	pub fn pen_width(&self) -> u32 {
		self.pen.width
	}

	pub fn pen_stroking(&self) -> bool {
		self.pen_stroke.is_some()
	}

	/// 开始一笔。full 仅在图片带旋转角度时给出；角度为 0 时传 None，直接在原图上画
	pub fn pen_begin(&mut self, img: &mut RgbaImage, full: Option<(RgbaImage, f32)>, p: Pos2) -> Option<Region> {
		let is_full = full.is_some();
		match full {
			Some((before, rotation)) => self.commit(before, rotation),
			None => self.selection = None,
		}
		let mut stroke = PenStroke {
			patch: Patch::default(),
			full: is_full,
			mask: vec![0; (img.width() * img.height()) as usize],
			prev: p,
			mid: p,
		};
		let r = paint_segment(&mut stroke, img, &self.pen, p, p); // 单击画一个点
		self.pen_stroke = Some(stroke);
		r
	}

	/// 鼠标移动到 p：用二次曲线（以上一点为控制点）接到新的中点，返回改动区域
	pub fn pen_move(&mut self, img: &mut RgbaImage, p: Pos2) -> Option<Region> {
		let s = self.pen_stroke.as_mut()?;
		let (m0, c) = (s.mid, s.prev);
		let m1 = pos2((c.x + p.x) / 2.0, (c.y + p.y) / 2.0);
		let n = (((m0.distance(c) + c.distance(m1)) / 2.0).ceil() as usize).clamp(1, 32);
		let (mut last, mut area) = (m0, None);
		for i in 1..=n {
			let t = i as f32 / n as f32;
			let (u, v, w) = ((1.0 - t) * (1.0 - t), 2.0 * (1.0 - t) * t, t * t);
			let q = (m0.to_vec2() * u + c.to_vec2() * v + m1.to_vec2() * w).to_pos2();
			area = union(area, paint_segment(s, img, &self.pen, last, q));
			last = q;
		}
		s.mid = m1;
		s.prev = p;
		area
	}

	/// 结束一笔：把最后半段补到鼠标位置，并记下这一笔的撤销记录
	pub fn pen_finish(&mut self, img: &mut RgbaImage) -> Option<Region> {
		let mut s = self.pen_stroke.take()?;
		let (a, b) = (s.mid, s.prev);
		let r = paint_segment(&mut s, img, &self.pen, a, b);
		if !s.full && !s.patch.tiles.is_empty() {
			self.push(Entry::Patch(s.patch));
		}
		r
	}

	pub fn brush_ui(&mut self, ui: &mut egui::Ui) {
		ui.weak("形状");
		ui.horizontal(|ui| {
			let w = (ui.available_width() - ui.spacing().item_spacing.x) / 2.0;
			for (shape, name) in [(BrushShape::Square, "正方形"), (BrushShape::Circle, "圆形")] {
				let button = egui::Button::selectable(self.brush_shape == shape, name);
				if ui.add_sized([w, 28.0], button).clicked() {
					self.brush_shape = shape;
				}
			}
		});
		ui.add_space(6.0);
		ui.weak("大小");
		ui.spacing_mut().slider_width = 150.0;
		ui.add(egui::Slider::new(&mut self.brush_size, 1..=500).logarithmic(true).suffix(" px"));
	}
}
// 判断鼠标抓到了选区的哪个部位。返回 (横向, 纵向)：
// Some(true) = 左/上边，Some(false) = 右/下边；(None, None) = 内部（移动）
fn hit_test(r: Rect, p: Pos2, locked: bool) -> Option<(Option<bool>, Option<bool>)> {
	if locked {
		return r.contains(p).then_some((None, None));
	}
	if !r.expand(GRAB).contains(p) {
		return None;
	}
	// 选区很小时收窄内侧抓取范围，保证中间还能用来移动
	let near = |v: f32, lo: f32, hi: f32| {
		let inner = GRAB.min((hi - lo) / 4.0);
		if v <= lo + inner {
			Some(true)
		} else if v >= hi - inner {
			Some(false)
		} else {
			None
		}
	};
	Some((near(p.x, r.left(), r.right()), near(p.y, r.top(), r.bottom())))
}

// 椭圆外变为全透明，边缘按覆盖率做抗锯齿
fn mask_ellipse(img: &mut RgbaImage) {
	let (rx, ry) = (img.width() as f32 / 2.0, img.height() as f32 / 2.0);
	let inside = |x: f32, y: f32| ((x - rx) / rx).powi(2) + ((y - ry) / ry).powi(2) <= 1.0;

	for (x, y, p) in img.enumerate_pixels_mut() {
		let (x, y) = (x as f32, y as f32);
		// 四个角都在椭圆内，整个像素就在内部
		if inside(x, y) && inside(x + 1.0, y) && inside(x, y + 1.0) && inside(x + 1.0, y + 1.0) {
			continue;
		}
		let hits = (0..16)
			.filter(|i| inside(x + ((i % 4) as f32 + 0.5) / 4.0, y + ((i / 4) as f32 + 0.5) / 4.0))
			.count() as u32;
		if hits == 0 {
			*p = image::Rgba([0, 0, 0, 0]);
		} else {
			p.0[3] = ((p.0[3] as u32 * hits + 8) / 16) as u8;
		}
	}
}

// 点是否在 w x h 的形状内（坐标相对形状左上角）
fn contains(tool: Tool, x: f32, y: f32, w: f32, h: f32) -> bool {
	if w <= 0.0 || h <= 0.0 {
		return false;
	}
	match tool {
		Tool::Rect => x >= 0.0 && y >= 0.0 && x <= w && y <= h,
		Tool::Ellipse => {
			let (rx, ry) = (w / 2.0, h / 2.0);
			((x - rx) / rx).powi(2) + ((y - ry) / ry).powi(2) <= 1.0
		}
		Tool::Eraser => false,
		Tool::Arrow => false,
		Tool::Line => false,
		Tool::Text => false,
		Tool::Pen => false,
	}
}

// 画边框：在外形状内、且不在内形状内的部分，按覆盖率混色
fn stroke_shape(img: &mut RgbaImage, tool: Tool, r: Region, pen: &Pen) {
	let (w, h, t) = (r.w as f32, r.h as f32, pen.width as f32);
	let outer = |x: f32, y: f32| contains(tool, x, y, w, h);
	let inner = |x: f32, y: f32| contains(tool, x - t, y - t, w - 2.0 * t, h - 2.0 * t);

	for py in 0..r.h.min(img.height().saturating_sub(r.y)) {
		for px in 0..r.w.min(img.width().saturating_sub(r.x)) {
			let (x, y) = (px as f32, py as f32);
			// 整个像素都在内部，跳过
			if inner(x, y) && inner(x + 1.0, y) && inner(x, y + 1.0) && inner(x + 1.0, y + 1.0) {
				continue;
			}
			// 4x4 超采样抗锯齿
			let hits = (0..16)
				.filter(|i| {
					let sx = x + ((i % 4) as f32 + 0.5) / 4.0;
					let sy = y + ((i / 4) as f32 + 0.5) / 4.0;
					outer(sx, sy) && !inner(sx, sy)
				})
				.count();
			if hits > 0 {
				let mut src = pen.color;
				src[3] = (src[3] as f32 * hits as f32 / 16.0).round() as u8;
				image::Pixel::blend(img.get_pixel_mut(r.x + px, r.y + py), &image::Rgba(src));
			}
		}
	}
}

// 用 fill 替换形状内的像素（含 alpha），边缘抗锯齿
fn fill_shape(img: &mut RgbaImage, tool: Tool, r: Region, fill: [u8; 4]) {
	let (w, h) = (r.w as f32, r.h as f32);
	for py in 0..r.h.min(img.height().saturating_sub(r.y)) {
		for px in 0..r.w.min(img.width().saturating_sub(r.x)) {
			let hits = (0..16)
				.filter(|i| {
					let x = px as f32 + ((i % 4) as f32 + 0.5) / 4.0;
					let y = py as f32 + ((i / 4) as f32 + 0.5) / 4.0;
					contains(tool, x, y, w, h)
				})
				.count();
			let p = img.get_pixel_mut(r.x + px, r.y + py);
			if hits == 16 {
				p.0 = fill;
			} else if hits > 0 {
				let c = hits as f32 / 16.0;
				let (da, fa) = (p.0[3] as f32 * (1.0 - c), fill[3] as f32 * c);
				let a = da + fa;
				if a > 0.0 {
					for i in 0..3 {
						p.0[i] = ((p.0[i] as f32 * da + fill[i] as f32 * fa) / a).round() as u8;
					}
				}
				p.0[3] = a.round() as u8;
			}
		}
	}
}

// 选区外侧一圈里出现最多的颜色；取不到时返回透明
fn surrounding_color(img: &RgbaImage, tool: Tool, r: Region) -> [u8; 4] {
	let (x0, y0) = (r.x as i64 - 1, r.y as i64 - 1);
	let (x1, y1) = ((r.x + r.w) as i64, (r.y + r.h) as i64);
	let mut points = Vec::new();
	match tool {
		Tool::Rect => {
			points.extend((x0..=x1).flat_map(|x| [(x, y0), (x, y1)]));
			points.extend((r.y as i64..y1).flat_map(|y| [(x0, y), (x1, y)]));
		}
		Tool::Ellipse => {
			let (rx, ry) = (r.w as f32 / 2.0, r.h as f32 / 2.0);
			let n = (r.w + r.h) * 2;
			points.extend((0..n).map(|i| {
				let (sin, cos) = (i as f32 / n as f32 * std::f32::consts::TAU).sin_cos();
				let x = r.x as f32 + rx + cos * (rx + 1.5);
				let y = r.y as f32 + ry + sin * (ry + 1.5);
				(x.floor() as i64, y.floor() as i64)
			}));
		}
		Tool::Eraser => {}
		Tool::Arrow => {}
		Tool::Line => {}
		Tool::Text => {}
		Tool::Pen => {}
	}
	let mut count = std::collections::HashMap::new();
	for (x, y) in points {
		if x >= 0 && y >= 0 && x < img.width() as i64 && y < img.height() as i64 {
			*count.entry(img.get_pixel(x as u32, y as u32).0).or_insert(0u32) += 1;
		}
	}
	count.into_iter().max_by_key(|&(_, n)| n).map_or([0; 4], |(c, _)| c)
}

// 按覆盖率 c 把像素替换为 fill（含 alpha）
fn mix(p: &mut image::Rgba<u8>, fill: [u8; 4], c: f32) {
	if c >= 1.0 {
		p.0 = fill;
		return;
	}
	let (da, fa) = (p.0[3] as f32 * (1.0 - c), fill[3] as f32 * c);
	let a = da + fa;
	if a > 0.0 {
		for i in 0..3 {
			p.0[i] = ((p.0[i] as f32 * da + fill[i] as f32 * fa) / a).round() as u8;
		}
	}
	p.0[3] = a.round() as u8;
}

// 方形（半边长 r）沿线段 from→from+d 扫过时是否盖住 q
fn square_hit(q: Pos2, from: Pos2, d: Vec2, r: f32) -> bool {
	let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
	for (o, dd) in [(q.x - from.x, d.x), (q.y - from.y, d.y)] {
		if dd.abs() < 1e-6 {
			if o.abs() > r {
				return false;
			}
		} else {
			let (a, b) = ((o - r) / dd, (o + r) / dd);
			lo = lo.max(a.min(b));
			hi = hi.min(a.max(b));
		}
	}
	lo <= hi
}

struct ArrowShape {
	shaft: [Pos2; 4],
	head: [Pos2; 3],
}

fn arrow_shape(a: Pos2, b: Pos2, width: f32) -> Option<ArrowShape> {
	let d = b - a;
	let len = d.length();
	if len < 1.0 {
		return None;
	}
	let dir = d / len;
	let n = vec2(-dir.y, dir.x);
	let head_len = (width * 4.0 + 6.0).min(len * 0.6); // 太短时箭头头部不超过六成
	let head_half = (head_len * 0.45).max(width);
	let base = b - dir * head_len;
	let half = (width / 2.0).min(head_half);
	Some(ArrowShape {
		shaft: [a + n * half, base + n * half, base - n * half, a - n * half],
		head: [base + n * head_half, b, base - n * head_half],
	})
}

// 直线：宽度为 width 的平头长方形，四个角
fn line_shape(a: Pos2, b: Pos2, width: f32) -> Option<[Pos2; 4]> {
	let d = b - a;
	let len = d.length();
	if len < 1.0 {
		return None;
	}
	let n = vec2(-d.y, d.x) / len * (width / 2.0);
	Some([a + n, b + n, b - n, a - n])
}

fn dist_to_segment(p: Pos2, a: Pos2, b: Pos2) -> f32 {
	let d = b - a;
	let t = ((p - a).dot(d) / d.length_sq().max(1e-6)).clamp(0.0, 1.0);
	p.distance(a + d * t)
}

// 点是否在凸多边形内（边界算内部）
fn in_convex(poly: &[Pos2], p: Pos2) -> bool {
	let (mut pos, mut neg) = (false, false);
	for i in 0..poly.len() {
		let (a, b) = (poly[i], poly[(i + 1) % poly.len()]);
		let cross = (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x);
		if cross > 0.0 {
			pos = true;
		} else if cross < 0.0 {
			neg = true;
		}
	}
	!(pos && neg)
}

// 把箭头画进图片，4x4 超采样抗锯齿；杆身和箭头头部取并集，半透明色也不会在接缝处叠加
fn stroke_arrow(img: &mut RgbaImage, a: Pos2, b: Pos2, pen: &Pen) {
	let Some(s) = arrow_shape(a, b, pen.width as f32) else {
		return;
	};
	let pts: Vec<Pos2> = s.shaft.iter().chain(s.head.iter()).copied().collect();
	let min = pts.iter().fold(pos2(f32::MAX, f32::MAX), |m, p| pos2(m.x.min(p.x), m.y.min(p.y)));
	let max = pts.iter().fold(pos2(f32::MIN, f32::MIN), |m, p| pos2(m.x.max(p.x), m.y.max(p.y)));
	let x0 = (min.x.floor() - 1.0).max(0.0) as u32;
	let y0 = (min.y.floor() - 1.0).max(0.0) as u32;
	let x1 = ((max.x.ceil() + 1.0).max(0.0) as u32).min(img.width());
	let y1 = ((max.y.ceil() + 1.0).max(0.0) as u32).min(img.height());
	let reach = s.head[0].distance(s.head[1]) / 2.0 + 1.5; // 离中轴线更远的像素一定不在箭头内

	for y in y0..y1 {
		for x in x0..x1 {
			let c = pos2(x as f32 + 0.5, y as f32 + 0.5);
			if dist_to_segment(c, a, b) > reach {
				continue;
			}
			let hits = (0..16)
				.filter(|i| {
					let q = pos2(x as f32 + ((i % 4) as f32 + 0.5) / 4.0, y as f32 + ((i / 4) as f32 + 0.5) / 4.0);
					in_convex(&s.shaft, q) || in_convex(&s.head, q)
				})
				.count();
			if hits > 0 {
				let mut src = pen.color;
				src[3] = (src[3] as f32 * hits as f32 / 16.0).round() as u8;
				image::Pixel::blend(img.get_pixel_mut(x, y), &image::Rgba(src));
			}
		}
	}
}



// 把直线画进图片，4x4 超采样抗锯齿
fn stroke_line(img: &mut RgbaImage, a: Pos2, b: Pos2, pen: &Pen) {
	let Some(quad) = line_shape(a, b, pen.width as f32) else {
		return;
	};
	let min = quad.iter().fold(pos2(f32::MAX, f32::MAX), |m, p| pos2(m.x.min(p.x), m.y.min(p.y)));
	let max = quad.iter().fold(pos2(f32::MIN, f32::MIN), |m, p| pos2(m.x.max(p.x), m.y.max(p.y)));
	let x0 = (min.x.floor() - 1.0).max(0.0) as u32;
	let y0 = (min.y.floor() - 1.0).max(0.0) as u32;
	let x1 = ((max.x.ceil() + 1.0).max(0.0) as u32).min(img.width());
	let y1 = ((max.y.ceil() + 1.0).max(0.0) as u32).min(img.height());
	let reach = pen.width as f32 / 2.0 + 1.5; // 离中轴线更远的像素一定不在直线内

	for y in y0..y1 {
		for x in x0..x1 {
			let c = pos2(x as f32 + 0.5, y as f32 + 0.5);
			if dist_to_segment(c, a, b) > reach {
				continue;
			}
			let hits = (0..16)
				.filter(|i| {
					let q = pos2(x as f32 + ((i % 4) as f32 + 0.5) / 4.0, y as f32 + ((i / 4) as f32 + 0.5) / 4.0);
					in_convex(&quad, q)
				})
				.count();
			if hits > 0 {
				let mut src = pen.color;
				src[3] = (src[3] as f32 * hits as f32 / 16.0).round() as u8;
				image::Pixel::blend(img.get_pixel_mut(x, y), &image::Rgba(src));
			}
		}
	}
}

// 把文字写进图片：用 ab_glyph 取字形轮廓，按覆盖率混色。
// size 是字号（em 的像素高度）；pos 是文字框左上角
fn stroke_text(img: &mut RgbaImage, pos: Pos2, text: &str, size: f32, color: [u8; 4]) {
	use ab_glyph::{point, Font, FontRef, PxScale, ScaleFont};
	let Ok(font) = FontRef::try_from_slice_and_index(FONT_DATA, 0) else {
		return;
	};
	// ab_glyph 的 PxScale 是“整行高度”，换算成以 em 为字号
	let em = font.units_per_em().unwrap_or(1000.0);
	let scale = PxScale::from(size * font.height_unscaled() / em);
	let scaled = font.as_scaled(scale);
	let baseline = pos.y + scaled.ascent();
	let (w, h) = (img.width() as i32, img.height() as i32);
	let mut x = pos.x;
	let mut prev = None;
	for ch in text.chars() {
		let id = font.glyph_id(ch);
		if let Some(p) = prev {
			x += scaled.kern(p, id);
		}
		let glyph = id.with_scale_and_position(scale, point(x, baseline));
		x += scaled.h_advance(id);
		prev = Some(id);
		let Some(outlined) = font.outline_glyph(glyph) else {
			continue; // 空格等没有轮廓
		};
		let b = outlined.px_bounds();
		let (bx, by) = (b.min.x.floor() as i32, b.min.y.floor() as i32);
		outlined.draw(|gx, gy, cov| {
			let (px, py) = (bx + gx as i32, by + gy as i32);
			if cov <= 0.0 || px < 0 || py < 0 || px >= w || py >= h {
				return;
			}
			let mut src = color;
			src[3] = (src[3] as f32 * cov.clamp(0.0, 1.0)).round() as u8;
			image::Pixel::blend(img.get_pixel_mut(px as u32, py as u32), &image::Rgba(src));
		});
	}
}

// 把一段圆头线画进 img（抗锯齿），只让覆盖度变大的像素重新混色
fn paint_segment(s: &mut PenStroke, img: &mut RgbaImage, pen: &Pen, a: Pos2, b: Pos2) -> Option<Region> {
	let radius = (pen.width as f32 / 2.0).max(0.5);
	let area = Rect::from_two_pos(a, b).expand(radius + 1.0);
	let x0 = area.min.x.floor().max(0.0) as u32;
	let y0 = area.min.y.floor().max(0.0) as u32;
	let x1 = (area.max.x.ceil().max(0.0) as u32).min(img.width());
	let y1 = (area.max.y.ceil().max(0.0) as u32).min(img.height());
	if x1 <= x0 || y1 <= y0 {
		return None;
	}
	s.patch.save(img, Region { x: x0, y: y0, w: x1 - x0, h: y1 - y0 });
	let w = img.width();
	for y in y0..y1 {
		for x in x0..x1 {
			let q = pos2(x as f32 + 0.5, y as f32 + 0.5);
			let cov = ((radius + 0.5 - dist_to_segment(q, a, b)).clamp(0.0, 1.0) * 255.0).round() as u8;
			let idx = (y * w + x) as usize;
			if cov > s.mask[idx] {
				s.mask[idx] = cov;
				let mut px = s.patch.original(x, y);
				let mut src = pen.color;
				src[3] = (src[3] as u32 * cov as u32 / 255) as u8;
				image::Pixel::blend(&mut px, &image::Rgba(src));
				img.put_pixel(x, y, px);
			}
		}
	}
	Some(Region { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
}

fn union(a: Option<Region>, b: Option<Region>) -> Option<Region> {
	match (a, b) {
		(Some(a), Some(b)) => {
			let (x0, y0) = (a.x.min(b.x), a.y.min(b.y));
			let (x1, y1) = ((a.x + a.w).max(b.x + b.w), (a.y + a.h).max(b.y + b.h));
			Some(Region { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
		}
		(a, None) => a,
		(None, b) => b,
	}
}
