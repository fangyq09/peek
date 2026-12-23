#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
use std::path::{Path, PathBuf};
use eframe::egui;
use egui::{Key, KeyboardShortcut, Modifiers};
use image::AnimationDecoder;
use std::time::{Duration, Instant};
use resvg::{tiny_skia, usvg};
use image::codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder};
use std::io::{Read, Seek, SeekFrom};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use fast_image_resize as fir;

mod editor;
use editor::{BrushShape, Editor, PickTarget, Tool, Undone};


use ui_kit::{flat_button, flat_menu_button, menu_value, setup_fonts, load_icon};

const APP_TITLE: &str = "轻看·轻剪";
const ANIM_MAX_BYTES: usize = 400 * 1024 * 1024; // 所有帧的像素总量上限

const SHORTCUTS: &[(KeyboardShortcut, Action)] = &[
	(KeyboardShortcut::new(Modifiers::COMMAND, Key::Z), Action::Undo),
	// 带 Shift 的要放在不带的前面
	(KeyboardShortcut::new(Modifiers::COMMAND, Key::O), Action::Open),
	(KeyboardShortcut::new(Modifiers::SHIFT, Key::S), Action::SaveAs),
	(KeyboardShortcut::new(Modifiers::COMMAND, Key::C), Action::Copy),
	(KeyboardShortcut::new(Modifiers::COMMAND, Key::V), Action::Paste),
	(KeyboardShortcut::new(Modifiers::SHIFT, Key::R), Action::RotateCcw),
	(KeyboardShortcut::new(Modifiers::NONE, Key::R), Action::RotateCw),
	(KeyboardShortcut::new(Modifiers::SHIFT, Key::A), Action::FullResolution),
	(KeyboardShortcut::new(Modifiers::NONE, Key::A), Action::ActualSize),
	(KeyboardShortcut::new(Modifiers::NONE, Key::F), Action::FitWindow),
	(KeyboardShortcut::new(Modifiers::COMMAND, Key::W), Action::FitWidth),
	(KeyboardShortcut::new(Modifiers::COMMAND, Key::H), Action::FitHeight),
	(KeyboardShortcut::new(Modifiers::NONE, Key::ArrowLeft), Action::Prev),
	(KeyboardShortcut::new(Modifiers::NONE, Key::ArrowRight), Action::Next),
	(KeyboardShortcut::new(Modifiers::NONE, Key::Q), Action::Quit),
	(KeyboardShortcut::new(Modifiers::SHIFT, Key::M), Action::SelectEllipse),
	(KeyboardShortcut::new(Modifiers::NONE, Key::M), Action::SelectRect),
	(KeyboardShortcut::new(Modifiers::NONE, Key::B), Action::DrawFrame),
	(KeyboardShortcut::new(Modifiers::NONE, Key::Delete), Action::Erase), 
	(KeyboardShortcut::new(Modifiers::NONE, Key::E), Action::Eraser),
	(KeyboardShortcut::new(Modifiers::NONE, Key::P), Action::Pencil),
];
enum FitMode {
	Width,
	Height,
}
#[derive(Clone, Copy)]
enum Action {
	Open,
	SaveAs,
	Copy,
	Paste,
	RotateCw,
	RotateCcw,
	ActualSize,
	FullResolution,
	FitWindow,
	FitWidth,
	FitHeight,
	Prev,
	Next,
	Quit,
	SelectRect,
	SelectEllipse,
	Undo,
	DrawFrame,
	Erase, 
	Eraser,
	Pencil,
}
// 编辑浮窗
#[derive(Clone, Copy, PartialEq)]
enum Panel {
	Crop,   // 裁剪
	Frame,  // 绘制图形
	Erase,  // 删除选区
	Eraser, // 橡皮擦
	Pencil, // 画笔
}

#[derive(Clone, Copy)]
enum AnimKind {
	Gif,
	Apng,
	WebP,
}
impl AnimKind {
	fn name(self) -> &'static str {
		match self {
			AnimKind::Gif => "GIF",
			AnimKind::Apng => "APNG",
			AnimKind::WebP => "WebP",
		}
	}
}

// 后台解码线程 → 主线程的消息
enum AnimMsg {
	Frame(image::RgbaImage, Duration),
	Done { truncated: bool }, // 全部解完（或达到上限/中途出错）
}
struct Anim {
	frames: Vec<(image::RgbaImage, std::time::Duration)>,
	idx: usize,
	next_at: std::time::Instant,
	rx: Option<Receiver<AnimMsg>>, // 解码结束后置为 None
	loading: bool,                 // 后台线程是否还在解码
	kind: AnimKind,
	size: [u32; 2],
	truncated: bool,
}


struct ImageViewer {
	texture: Option<egui::TextureHandle>,
	current_path: Option<PathBuf>,
	canvas_size: egui::Vec2,
	zoom: f32,
	pan: egui::Vec2,
	rotation_deg: f32,
	image_extensions: Vec<String>,
	status: String,
	pending_fit: bool,
	bg_color: egui::Color32,
	source: Option<image::RgbaImage>, // 原图像素，另存为时使用
	anim: Option<Anim>,
	svg_edge: f32,                      // 当前 SVG 渲染的长边像素
	svg_custom_edge: f32,               // “自定义尺寸”输入框的值
	svg_probe: Option<(PathBuf, bool)>, // is_svg 的结果缓存，避免每帧读文件
	max_display_edge: Option<u32>,
	swap_zoom_modes: bool,
	show_help: bool,
	last_command_time: f64, // 最近一次 Ctrl（Command）处于按下状态的时间，用于判断“先松 Ctrl 后松 V”
	editor: Editor,
	downscaled: bool, // 当前像素是否为缩小版
	panel: Option<Panel>, // 当前打开的浮窗，同一时间最多一个
}

impl Default for ImageViewer {
	fn default() -> Self {
		let exts: Vec<String> = [
			"png", "jpg", "jpeg", "webp", "bmp", "gif", "tif", "tiff", "ico", "tga", "svg",
		]
		.into_iter()
		.map(str::to_owned)
		.collect();
		Self {
			texture: None,
			current_path: None,
			canvas_size: egui::Vec2::ZERO,
			zoom: 1.0,
			pan: egui::Vec2::ZERO,
			rotation_deg: 0.0,
			image_extensions: exts,
			status: "点击“打开图片”开始".to_owned(),
			pending_fit: false,
			bg_color: egui::Color32::from_gray(27),
			source: None,
			anim: None,
			svg_edge: 1024.0,
			svg_custom_edge: 1024.0,
			svg_probe: None,
			max_display_edge: Some(4096),
			swap_zoom_modes: false, //默认以布画为中心：false 
			show_help: false,
			last_command_time: f64::NEG_INFINITY,
			editor: Editor::default(),
			downscaled: false,
			panel: None,
		}
	}
}

// 图片按当前角度旋转后，外接矩形的宽高（单位：未缩放的像素）
impl ImageViewer {
	fn rotated_extent(&self, tex_size: egui::Vec2) -> (f32, f32) {
		let (sin, cos) = self.rotation_deg.to_radians().sin_cos();
		let (sin, cos) = (sin.abs(), cos.abs());
		(
			tex_size.x * cos + tex_size.y * sin,
			tex_size.x * sin + tex_size.y * cos,
		)
	}
}

impl ImageViewer {
	fn reset_view(&mut self) {
		self.zoom = 1.0;
		self.pan = egui::Vec2::ZERO;
	}
	fn rotate_by(&mut self, angle_deg: f32) {
        self.rotation_deg = (self.rotation_deg + angle_deg) % 360.0;
        if self.rotation_deg < 0.0 {
            self.rotation_deg += 360.0;
        }
    }
fn fit_to(&mut self, mode: FitMode) {
		let Some(tex_size) = self.texture.as_ref().map(|t| t.size_vec2()) else {
			return;
		};
		if self.canvas_size.x <= 0.0 || self.canvas_size.y <= 0.0 {
			return;
		}

		let (eff_w, eff_h) = self.rotated_extent(tex_size);

		let target_zoom = match mode {
			FitMode::Width => self.canvas_size.x / eff_w,
			FitMode::Height => self.canvas_size.y / eff_h,
		};

		self.zoom = target_zoom.clamp(0.05, 20.0);
		self.pan = egui::Vec2::ZERO;
	}
// 适应窗口：完整显示整张图片。
// allow_upscale = false 时，小图保持原尺寸，不放大。
fn fit_inside(&mut self, allow_upscale: bool) {
	let Some(tex_size) = self.texture.as_ref().map(|t| t.size_vec2()) else {
		return;
	};
	if self.canvas_size.x <= 0.0 || self.canvas_size.y <= 0.0 {
		return;
	}

	let (eff_w, eff_h) = self.rotated_extent(tex_size);

	let mut zoom = (self.canvas_size.x / eff_w).min(self.canvas_size.y / eff_h);
	if !allow_upscale {
		zoom = zoom.min(1.0);
	}
	self.zoom = zoom.clamp(0.05, 20.0);
	self.pan = egui::Vec2::ZERO;
}
}
//图片缩放逻辑
impl ImageViewer {
	const MIN_ZOOM: f32 = 0.05;
	const MAX_ZOOM: f32 = 20.0;

	// 以画布中心为锚点按倍率因子缩放（适合快捷键放大/缩小）
	fn zoom_by_at_center(&mut self, factor: f32) {
		if self.texture.is_none() {
			return;
		}
		let old_zoom = self.zoom;
		let new_zoom = (old_zoom * factor).clamp(Self::MIN_ZOOM, Self::MAX_ZOOM);
		let ratio = new_zoom / old_zoom;
		self.pan *= ratio;
		self.zoom = new_zoom;
	}

	// 以指定屏幕坐标为锚点按倍率因子缩放（适合 Ctrl + 滚轮）
	fn zoom_by_at_point(&mut self, factor: f32, anchor: egui::Pos2, canvas_center: egui::Pos2) {
		if self.texture.is_none() {
			return;
		}
		let old_zoom = self.zoom;
		let new_zoom = (old_zoom * factor).clamp(Self::MIN_ZOOM, Self::MAX_ZOOM);
		let ratio = new_zoom / old_zoom;

		let offset_from_center = anchor - canvas_center;
		self.pan = offset_from_center * (1.0 - ratio) + self.pan * ratio;
		self.zoom = new_zoom;
	}
}

// 把 RGBA 像素显示为当前图片（文件和剪贴板共用）
impl ImageViewer {
	fn show_rgba(
		&mut self,
		ctx: &egui::Context,
		name: &str,
		size: [usize; 2],
		rgba: &[u8],
		path: Option<PathBuf>,
	) {
		let color_image = egui::ColorImage::from_rgba_unmultiplied(size, rgba);
		self.texture = Some(ctx.load_texture(
			name,
			color_image,
			egui::TextureOptions::LINEAR,
		));
		self.current_path = path;
		self.reset_view();
		self.rotation_deg = 0.0;
		self.pending_fit = true;
		self.anim = None;
		self.source = image::RgbaImage::from_raw(size[0] as u32, size[1] as u32, rgba.to_vec());
		self.editor.reset();
		self.downscaled = false;
		self.set_window_title(ctx);
		self.status = format!("尺寸: {}x{}", size[0], size[1]);
	}
}
//SVG图片处理
impl ImageViewer {
	//fn is_svg(path: &Path) -> bool {
	//	path.extension()
	//		.and_then(|e| e.to_str())
	//		.is_some_and(|e| e.eq_ignore_ascii_case("svg") || e.eq_ignore_ascii_case("svgz"))
	//}
	fn is_svg(path: &Path) -> bool {
	let Ok(f) = std::fs::File::open(path) else {
		return false;
	};
	let mut head = Vec::new();
	if f.take(4096).read_to_end(&mut head).is_err() {
		return false;
	}

	// svgz 是 gzip 压缩的 SVG，没有可读的文本特征，只能结合扩展名判断
	if head.starts_with(&[0x1f, 0x8b]) {
		return path
			.extension()
			.and_then(|e| e.to_str())
			.is_some_and(|e| e.eq_ignore_ascii_case("svgz"));
	}

	// 去掉 UTF-8 BOM
	let head = head.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&head);
	let text = String::from_utf8_lossy(head).to_ascii_lowercase();

	// 以 '<' 开头（排除 PNG、JPEG 等二进制文件），含 <svg 标签，
	// 并排除内嵌了 svg 的 HTML 页面
	text.trim_start().starts_with('<') && text.contains("<svg") && !text.contains("<html")
}

	fn load_svg(&mut self, ctx: &egui::Context, path: &Path, max_edge: f32) {

		let data = match std::fs::read(path) {
			Ok(d) => d,
			Err(err) => {
				self.status = format!("无法打开文件: {err}");
				return;
			}
		};

		let mut opt = usvg::Options::default();
		opt.fontdb_mut().load_system_fonts(); // 否则 SVG 里的文字不显示

		let tree = match usvg::Tree::from_data(&data, &opt) {
			Ok(t) => t,
			Err(err) => {
				self.status = format!("SVG 解析失败: {err}");
				return;
			}
		};

		let svg_size = tree.size();
		let (w, h) = (svg_size.width(), svg_size.height());
		if w <= 0.0 || h <= 0.0 {
			self.status = "SVG 尺寸无效".to_owned();
			return;
		}

		// 长边渲染到 2048 像素，之后和普通图片一样缩放
		//const TARGET: f32 = 2048.0;
		//let scale = TARGET / w.max(h);
		let target = max_edge.max(1.0);
		let scale = target / w.max(h);
		let pw = ((w * scale).round() as u32).max(1);
		let ph = ((h * scale).round() as u32).max(1);

		let Some(mut pixmap) = tiny_skia::Pixmap::new(pw, ph) else {
			self.status = "SVG 渲染失败：无法创建画布".to_owned();
			return;
		};
		resvg::render(
			&tree,
			tiny_skia::Transform::from_scale(scale, scale),
			&mut pixmap.as_mut(),
		);

		// resvg 输出的是预乘 alpha，必须用 premultiplied，否则半透明边缘发黑
		let size = [pw as usize, ph as usize];
		let color_image = egui::ColorImage::from_rgba_premultiplied(size, pixmap.data());

		let mut raw = Vec::with_capacity(pw as usize * ph as usize * 4);
		for p in pixmap.pixels() {
			let c = p.demultiply();
			raw.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
		}
		self.source = image::RgbaImage::from_raw(pw, ph, raw);

		self.texture = Some(ctx.load_texture(
			path.to_string_lossy(),
			color_image,
			egui::TextureOptions::LINEAR,
		));
		self.current_path = Some(path.to_path_buf());
		self.svg_edge = target;
		self.editor.reset();
		self.downscaled = false;
		self.reset_view();
		self.rotation_deg = 0.0;
		self.pending_fit = true;
		self.anim = None;
		self.set_window_title(ctx);
		self.status = format!("SVG 原始尺寸: {:.0}x{:.0}", w, h);
	}
}
fn decode_animation_thread(
	path: PathBuf,
	kind: AnimKind,
	tx: Sender<AnimMsg>,
	ctx: egui::Context,
) {
	let run = || -> Option<bool> {
		let file = std::fs::File::open(&path).ok()?;
		let reader = std::io::BufReader::new(file);

		let frames_iter = match kind {
			AnimKind::Gif => GifDecoder::new(reader).ok()?.into_frames(),
			AnimKind::Apng => {
				let d = PngDecoder::new(reader).ok()?;
				if !d.is_apng().unwrap_or(false) {
					return None;
				}
				d.apng().ok()?.into_frames()
			}
			AnimKind::WebP => WebPDecoder::new(reader).ok()?.into_frames(),
		};

		let mut dims: Option<(u32, u32)> = None;
		let mut total = 0usize;
		let mut truncated = false;

		for frame in frames_iter {
			let Ok(frame) = frame else { break }; // 中途出错，保留已解出的帧
			let (n, d) = frame.delay().numer_denom_ms();
			let mut ms = n as f32 / d.max(1) as f32;
			if ms <= 10.0 {
				ms = 100.0; // 浏览器的惯例：过小或为 0 的延时按 100ms 处理
			}
			let buf = frame.into_buffer();

			// 帧尺寸必须一致，否则停止
			match dims {
				None => dims = Some(buf.dimensions()),
				Some(d) if d != buf.dimensions() => break,
				_ => {}
			}
			total += buf.as_raw().len();
			if total > ANIM_MAX_BYTES {
				truncated = true;
				break;
			}
			let delay = Duration::from_secs_f32(ms / 1000.0);
			// 接收端已被丢弃（用户切换了图片）→ 直接结束线程
			if tx.send(AnimMsg::Frame(buf, delay)).is_err() {
				return Some(false);
			}
			ctx.request_repaint(); // 唤醒 UI 线程来收帧
		}
		Some(truncated)
	};

	if let Some(truncated) = run() {
		let _ = tx.send(AnimMsg::Done { truncated });
		ctx.request_repaint();
	}
	// run() 返回 None（打开/解码器创建失败）时不发任何消息，
	// tx 随线程结束被丢弃，主线程的 recv() 会得到 Err。
}
//动态图
impl ImageViewer {
	// 尝试按动图加载（GIF / APNG / 动态 WebP）。
	// 返回 true 表示已处理；false 表示不是动图或解码失败，调用方继续走静态图流程。
	//fn load_animation(&mut self, ctx: &egui::Context, path: &Path) -> bool {

	//	let Ok(file) = std::fs::File::open(path) else {
	//		return false;
	//	};
	//	let reader = std::io::BufReader::new(file);

	//	let kind;
	//	let frames_iter = if Self::is_gif(path) {
	//		kind = "GIF";
	//		GifDecoder::new(reader).ok().map(|d| d.into_frames())
	//	} else if Self::is_apng(path) {
	//		kind = "APNG";
	//		PngDecoder::new(reader).ok().and_then(|d| {
	//			if d.is_apng().unwrap_or(false) {
	//				d.apng().ok().map(|a| a.into_frames())
	//			} else {
	//				None
	//			}
	//		})
	//	} else if Self::is_animated_webp(path) {
	//		kind = "WebP";
	//		WebPDecoder::new(reader).ok().map(|d| d.into_frames())
	//	} else {
	//		return false;
	//	};
	//	let Some(frames_iter) = frames_iter else {
	//		return false;
	//	};

	//	const MAX_BYTES: usize = 400 * 1024 * 1024; // 所有帧的像素总量上限
	//	let mut frames: Vec<(image::RgbaImage, Duration)> = Vec::new();
	//	let mut total = 0usize;
	//	let mut truncated = false;

	//	for frame in frames_iter {
	//		let Ok(frame) = frame else { break }; // 中途出错，保留已解出的帧
	//		let (n, d) = frame.delay().numer_denom_ms();
	//		let mut ms = n as f32 / d.max(1) as f32;
	//		if ms <= 10.0 {
	//			ms = 100.0; // 浏览器的惯例：过小或为 0 的延时按 100ms 处理
	//		}
	//		let buf = frame.into_buffer();
	//		total += buf.as_raw().len();
	//		if total > MAX_BYTES {
	//			truncated = true;
	//			break;
	//		}
	//		frames.push((buf, Duration::from_secs_f32(ms / 1000.0)));
	//	}

	//	if frames.len() < 2 {
	//		return false; // 单帧，走静态流程
	//	}
	//	let (w, h) = frames[0].0.dimensions();
	//	if frames.iter().any(|(f, _)| f.dimensions() != (w, h)) {
	//		return false; // 帧尺寸不一致，不处理
	//	}

	//	let size = [w as usize, h as usize];
	//	let first = egui::ColorImage::from_rgba_unmultiplied(size, frames[0].0.as_raw());
	//	self.texture = Some(ctx.load_texture(
	//		path.to_string_lossy(),
	//		first,
	//		egui::TextureOptions::LINEAR,
	//	));
	//	self.source = Some(frames[0].0.clone()); // 另存为保存的是"当前帧"
	//	let count = frames.len();
	//	let first_delay = frames[0].1;
	//	self.anim = Some(Anim {
	//		frames,
	//		idx: 0,
	//		next_at: Instant::now() + first_delay,
	//	});

	//	self.current_path = Some(path.to_path_buf());
	//	self.reset_view();
	//	self.rotation_deg = 0.0;
	//	self.pending_fit = true;
	//	self.set_window_title(ctx);
	//	self.status = format!(
	//		"{kind} {w}x{h}，{count} 帧{}",
	//		if truncated { "（超出内存上限，已截断）" } else { "" }
	//	);
	//	true
	//}
// 尝试按动图加载（GIF / APNG / 动态 WebP）。
// 只同步等待第一帧，其余帧由后台线程继续解码。
// 返回 true 表示已处理；false 表示不是动图或解码失败，调用方继续走静态图流程。
fn load_animation(&mut self, ctx: &egui::Context, path: &Path) -> bool {
	let kind = if Self::is_gif(path) {
		AnimKind::Gif
	} else if Self::is_apng(path) {
		AnimKind::Apng
	} else if Self::is_animated_webp(path) {
		AnimKind::WebP
	} else {
		return false;
	};

	let (tx, rx) = mpsc::channel();
	{
		let ctx = ctx.clone();
		let path = path.to_path_buf();
		std::thread::spawn(move || decode_animation_thread(path, kind, tx, ctx));
	}

	// 只阻塞等第一帧（通常几十毫秒）
	let (first_img, first_delay) = match rx.recv() {
		Ok(AnimMsg::Frame(img, d)) => (img, d),
		_ => return false, // 失败或没有帧，走静态流程
	};

	let (w, h) = first_img.dimensions();
	let size = [w as usize, h as usize];
	let first = egui::ColorImage::from_rgba_unmultiplied(size, first_img.as_raw());
	self.texture = Some(ctx.load_texture(
		path.to_string_lossy(),
		first,
		egui::TextureOptions::LINEAR,
	));
	self.source = Some(first_img.clone()); // 另存为保存的是"当前帧"
	self.editor.reset();
	self.downscaled = false;

	self.anim = Some(Anim {
		frames: vec![(first_img, first_delay)],
		idx: 0,
		next_at: Instant::now() + first_delay,
		rx: Some(rx),
		loading: true,
		kind,
		size: [w, h],
		truncated: false,
	});

	self.current_path = Some(path.to_path_buf());
	self.reset_view();
	self.rotation_deg = 0.0;
	self.pending_fit = true;
	self.set_window_title(ctx);
	self.status = format!("{} {w}x{h}，正在加载…", kind.name());
	true
}
	// 每帧调用：到点就切下一帧，并安排下一次刷新
	//fn advance_animation(&mut self, ctx: &egui::Context) {

	//	let Some(anim) = self.anim.as_mut() else {
	//		return;
	//	};
	//	let now = Instant::now();
	//	if now >= anim.next_at {
	//		anim.idx = (anim.idx + 1) % anim.frames.len();
	//		let (img, delay) = &anim.frames[anim.idx];
	//		anim.next_at = now + *delay;

	//		let size = [img.width() as usize, img.height() as usize];
	//		let ci = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
	//		if let Some(tex) = self.texture.as_mut() {
	//			tex.set(ci, egui::TextureOptions::LINEAR);
	//		}
	//		self.source = Some(img.clone());
	//	}
	//	// egui 没事件时不会重绘，必须主动要求在下一帧的时间点刷新，否则动图会停住
	//	ctx.request_repaint_after(anim.next_at.saturating_duration_since(Instant::now()));
	//}
// 每帧调用：收取后台新解出的帧；到点就切下一帧，并安排下一次刷新
fn advance_animation(&mut self, ctx: &egui::Context) {
	let Some(anim) = self.anim.as_mut() else {
		return;
	};

	// 1. 收取后台线程已解出的帧
	let was_loading = anim.loading;
	let mut got_new = false;
	if let Some(rx) = anim.rx.as_ref() {
		loop {
			match rx.try_recv() {
				Ok(AnimMsg::Frame(img, d)) => {
					anim.frames.push((img, d));
					got_new = true;
				}
				Ok(AnimMsg::Done { truncated }) => {
					anim.truncated = truncated;
					anim.loading = false;
				}
				Err(TryRecvError::Empty) => break,
				Err(TryRecvError::Disconnected) => {
					anim.loading = false; // 线程结束或崩溃
					break;
				}
			}
		}
	}
	if !anim.loading {
		anim.rx = None;
	}

	// 2. 更新状态栏文字
	if got_new || (was_loading && !anim.loading) {
		let [w, h] = anim.size;
		let n = anim.frames.len();
		self.status = if anim.loading {
			format!("{} {w}x{h}，正在加载… 已解码 {n} 帧", anim.kind.name())
		} else {
			format!(
				"{} {w}x{h}，{n} 帧{}",
				anim.kind.name(),
				if anim.truncated { "（超出内存上限，已截断）" } else { "" }
			)
		};
	}

	// 3. 已解完且只有一帧：相当于静态图，不需要继续刷新
	if !anim.loading && anim.frames.len() < 2 {
		return;
	}

	// 4. 到点切帧
	let now = Instant::now();
	if now >= anim.next_at {
		let n = anim.frames.len();
		let next_idx = if anim.idx + 1 < n {
			Some(anim.idx + 1)
		} else if !anim.loading {
			Some(0) // 全部解完，循环播放
		} else {
			// 播放追上了解码进度：停在当前帧，稍后再看
			anim.next_at = now + Duration::from_millis(30);
			None
		};

		if let Some(i) = next_idx {
			anim.idx = i;
			let (img, delay) = &anim.frames[i];
			anim.next_at = now + *delay;

			let size = [img.width() as usize, img.height() as usize];
			let ci = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
			if let Some(tex) = self.texture.as_mut() {
				tex.set(ci, egui::TextureOptions::LINEAR);
			}
			self.source = Some(img.clone());
		}
	}

	// egui 没事件时不会重绘，必须主动要求在下一帧的时间点刷新，否则动图会停住
	ctx.request_repaint_after(anim.next_at.saturating_duration_since(Instant::now()));
}
}
impl ImageViewer {
	// 动态 gif
	fn is_gif(path: &Path) -> bool {
		let Ok(mut f) = std::fs::File::open(path) else {
			return false;
		};
		let mut magic = [0u8; 6];
		f.read_exact(&mut magic).is_ok() && (&magic == b"GIF87a" || &magic == b"GIF89a")
	}
	// APNG：PNG 文件里，在第一个 IDAT 之前出现 acTL 块
	fn is_apng(path: &Path) -> bool {

		let Ok(mut f) = std::fs::File::open(path) else {
			return false;
		};
		let mut sig = [0u8; 8];
		if f.read_exact(&mut sig).is_err()
			|| sig != [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
		{
			return false;
		}
		loop {
			let mut head = [0u8; 8]; // 4 字节长度 + 4 字节块类型
			if f.read_exact(&mut head).is_err() {
				return false;
			}
			let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
			match &head[4..8] {
				b"acTL" => return true,
				b"IDAT" => return false,
				_ => {}
			}
			// 跳过块数据和 4 字节 CRC
			if f.seek(SeekFrom::Current(len as i64 + 4)).is_err() {
				return false;
			}
		}
	}

	// 动态 WebP：文件头是 RIFF/WEBP/VP8X，且 VP8X 标志位里的动画位（0x02）为 1
	fn is_animated_webp(path: &Path) -> bool {

		let Ok(mut f) = std::fs::File::open(path) else {
			return false;
		};
		let mut h = [0u8; 21];
		f.read_exact(&mut h).is_ok()
			&& &h[0..4] == b"RIFF"
			&& &h[8..12] == b"WEBP"
			&& &h[12..16] == b"VP8X"
			&& h[20] & 0x02 != 0
	}
}
//加载按钮
impl ImageViewer {
	fn load_image(&mut self, ctx: &egui::Context, path: &Path) {
		if Self::is_svg(path) {
			self.load_svg(ctx, path, 1024.0);
			return;
		}
		if self.load_animation(ctx, path) {
			return;
		}

		let max_edge = self.max_display_edge;

		let reader = match image::ImageReader::open(path) {
			Ok(r) => r,
			Err(err) => {
				self.status = format!("无法打开文件: {err}");
				return;
			}
		};

		// 尝试根据文件内容识别格式（无扩展名也能识别）
		let reader = match reader.with_guessed_format() {
			Ok(r) => r,
			Err(err) => {
				self.status = format!("格式识别失败: {err}");
				return;
			}
		};

		if reader.format().is_none() {
			self.status = format!("“{}”不是受支持的图像文件", path.display());
			return;
		}

		match reader.decode() {
			Ok(img) => {
				let (ow, oh) = (img.width(), img.height());
				let rgba = img.to_rgba8();
				let rgba = match max_edge {
					Some(limit) if rgba.width() > limit || rgba.height() > limit => {
						resize_rgba_fit(rgba, limit).unwrap_or_else(|| img.thumbnail(limit, limit).to_rgba8())
					}
					_ => rgba,
				};
				let size = [rgba.width() as usize, rgba.height() as usize];
				self.show_rgba(
					ctx,
					&path.to_string_lossy(),
					size,
					rgba.as_raw(),
					Some(path.to_path_buf()),
				);
				self.downscaled = size[0] as u32 != ow || size[1] as u32 != oh;
				if size[0] as u32 != ow || size[1] as u32 != oh {
					self.status = format!("原图 {ow}x{oh} 显示 {}x{}（Shift+A原图显示）", size[0], size[1]);
				} else if max_edge.is_none() {
					self.status = format!("原始尺寸: {ow}x{oh}");
				}
			}
			Err(err) => {
				self.status = format!("不是有效的图像或已损坏: {err}");
			}
		}
	}
}
impl ImageViewer {
	fn set_window_title(&self, ctx: &egui::Context) {
		let title = match &self.current_path {
			Some(path) => format!("{} - {APP_TITLE}", path.display()),
			None => APP_TITLE.to_owned(),
		};
		ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
	}
}
impl ImageViewer {
	// 取消 4096 最大边长限制，以原始尺寸解析并重载当前图片
	fn set_full_resolution(&mut self, ctx: &egui::Context) {
		if self.editor.has_edits() {
			self.status = "重新载入会丢失编辑结果，请先另存为或 Ctrl+Z 撤销".to_owned();
			return;
		}
		self.max_display_edge = None;

		let Some(path) = self.current_path.clone() else {
			self.status = "已切换为原始尺寸解析（无上限）".to_owned();
			return;
		};

		let prev_zoom = self.zoom;
		let prev_pan = self.pan;
		let prev_rot = self.rotation_deg;

		self.load_image(ctx, &path);

		// 保留当前视角与旋转，避免重载后突然跳回适应窗口
		self.zoom = prev_zoom;
		self.pan = prev_pan;
		self.rotation_deg = prev_rot;
		self.pending_fit = false;

		if !self.status.contains("原始尺寸") {
			self.status = format!("{}（原始尺寸解析）", self.status);
		}
	}
}
// 等比缩小，使长边 <= limit。失败返回 None，调用方回退到 image 自带的 thumbnail
fn resize_rgba_fit(src: image::RgbaImage, limit: u32) -> Option<image::RgbaImage> {
    let (w, h) = src.dimensions();
    let s = limit as f32 / w.max(h) as f32;
    let dw = ((w as f32 * s).round() as u32).max(1);
    let dh = ((h as f32 * s).round() as u32).max(1);

    let mut src_img = fir::images::Image::from_vec_u8(w, h, src.into_raw(), fir::PixelType::U8x4).ok()?;
    let mut dst_img = fir::images::Image::new(dw, dh, fir::PixelType::U8x4);

    // 带透明度的图要先预乘 alpha，缩放后再还原，否则半透明边缘会发黑或发白
    let mul_div = fir::MulDiv::default();
    mul_div.multiply_alpha_inplace(&mut src_img).ok()?;

    let opts = fir::ResizeOptions::new()
        .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Bilinear));
    fir::Resizer::new().resize(&src_img, &mut dst_img, &opts).ok()?;

    mul_div.divide_alpha_inplace(&mut dst_img).ok()?;
    image::RgbaImage::from_raw(dw, dh, dst_img.into_vec())
}

// 超过 max 个字符时省略中间部分，保留开头和结尾（按字符截取，中文安全）
fn shorten(text: &str, max: usize) -> String {
	let n = text.chars().count();
	if n <= max {
		return text.to_owned();
	}
	let head = max.saturating_sub(1) / 3;
	let tail = max.saturating_sub(1) - head;
	let start: String = text.chars().take(head).collect();
	let end: String = text.chars().skip(n - tail).collect();
	format!("{start}…{end}")
}
//保存图片辅助函数
impl ImageViewer {
	fn save_as_dialog(&mut self, frame: &eframe::Frame) {
		if self.source.is_none() {
			self.status = "没有可保存的图片".to_owned();
			return;
		}

		let stem = self
			.current_path
			.as_ref()
			.and_then(|p| p.file_stem())
			.map(|s| s.to_string_lossy().into_owned())
			.unwrap_or_else(|| "clipboard".to_owned());

		let name = if self.editor.has_edits() {
			format!("{stem}_crop.png")
		} else {
			format!("{stem}.png")
		};

		let mut dialog = rfd::FileDialog::new()
			//.set_file_name(format!("{stem}.png"))
			.set_file_name(name)
			.add_filter("PNG", &["png"])
			.add_filter("JPEG", &["jpg", "jpeg"])
			.add_filter("WebP", &["webp"])
			.add_filter("BMP", &["bmp"])
			.add_filter("TIFF", &["tif", "tiff"]);
		if let Some(dir) = self.current_path.as_ref().and_then(|p| p.parent()) {
			dialog = dialog.set_directory(dir);
		}

		let Some(mut path) = dialog.set_parent(frame).save_file() else {
			return;
		};
		if path.extension().is_none() {
			path.set_extension("png");
		}
		let is_jpeg = path
			.extension()
			.and_then(|e| e.to_str())
			.is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"));

		let Some(src) = self.source.as_ref() else {
			return;
		};
		let out = Self::rotated_image(src, self.rotation_deg);

		let result = if is_jpeg {
			// JPEG 没有透明通道：垫白底再存
			let mut bg = image::RgbaImage::from_pixel(
				out.width(),
				out.height(),
				image::Rgba([255, 255, 255, 255]),
			);
			image::imageops::overlay(&mut bg, &out, 0, 0);
			image::DynamicImage::ImageRgba8(bg).to_rgb8().save(&path)
		} else {
			out.save(&path)
		};

		let msg = match result {
			Ok(()) => format!("已保存: {}", path.display()),
			Err(err) => format!("保存失败: {err}"),
		};
		self.status = shorten(&msg, 60);
	}

	/// 按顺时针角度旋转，输出外接矩形大小的图，空白处透明
	fn rotated_image(src: &image::RgbaImage, deg: f32) -> image::RgbaImage {
		let d = deg.rem_euclid(360.0);
		if d < 0.01 || d > 359.99 {
			return src.clone();
		}
		if (d - 90.0).abs() < 0.01 {
			return image::imageops::rotate90(src);
		}
		if (d - 180.0).abs() < 0.01 {
			return image::imageops::rotate180(src);
		}
		if (d - 270.0).abs() < 0.01 {
			return image::imageops::rotate270(src);
		}

		let (w, h) = (src.width() as f32, src.height() as f32);
		let (sin, cos) = d.to_radians().sin_cos();
		let ow = (w * cos.abs() + h * sin.abs()).ceil().max(1.0) as u32;
		let oh = (w * sin.abs() + h * cos.abs()).ceil().max(1.0) as u32;
		let mut out = image::RgbaImage::new(ow, oh); // 默认全透明
		let (ocx, ocy) = (ow as f32 / 2.0, oh as f32 / 2.0);
		let (scx, scy) = (w / 2.0, h / 2.0);

		for y in 0..oh {
			for x in 0..ow {
				let dx = x as f32 + 0.5 - ocx;
				let dy = y as f32 + 0.5 - ocy;
				// 反向旋转，找到这个输出像素在原图里的位置
				let sx = cos * dx + sin * dy + scx;
				let sy = -sin * dx + cos * dy + scy;
				if sx >= 0.0 && sy >= 0.0 && sx < w && sy < h {
					out.put_pixel(x, y, Self::bilinear(src, sx, sy));
				}
			}
		}
		out
	}

	fn bilinear(src: &image::RgbaImage, x: f32, y: f32) -> image::Rgba<u8> {
		let (w, h) = (src.width() as i32, src.height() as i32);
		let (fx, fy) = (x - 0.5, y - 0.5);
		let (x0f, y0f) = (fx.floor(), fy.floor());
		let (tx, ty) = (fx - x0f, fy - y0f);
		let (x0, y0) = (x0f as i32, y0f as i32);
		let p = |xx: i32, yy: i32| {
			src.get_pixel(xx.clamp(0, w - 1) as u32, yy.clamp(0, h - 1) as u32).0
		};
		let (a, b, c, d) = (p(x0, y0), p(x0 + 1, y0), p(x0, y0 + 1), p(x0 + 1, y0 + 1));
		let mut out = [0u8; 4];
		for i in 0..4 {
			let top = a[i] as f32 * (1.0 - tx) + b[i] as f32 * tx;
			let bot = c[i] as f32 * (1.0 - tx) + d[i] as f32 * tx;
			out[i] = (top * (1.0 - ty) + bot * ty).round().clamp(0.0, 255.0) as u8;
		}
		image::Rgba(out)
	}
}
impl ImageViewer {
	fn with_initial_path(ctx: &egui::Context, initial_path: Option<PathBuf>) -> Self {
		let mut viewer = Self::default();
		if let Some(path) = initial_path {
			viewer.load_image(ctx, &path);
		}
		viewer
	}
}
// 拖拽打开文件
impl ImageViewer {
	fn handle_dropped_files(&mut self, ctx: &egui::Context) {
		let dropped = ctx.input(|i| i.raw.dropped_files.clone());
		if let Some(path) = dropped.into_iter().find_map(|f| f.path) {
			self.load_image(ctx, &path);
		}
	}

	fn show_drag_overlay(&self, ctx: &egui::Context) {
		let is_hovering_files = ctx.input(|i| !i.raw.hovered_files.is_empty());
		if !is_hovering_files {
			return;
		}

		egui::Area::new(egui::Id::new("drag_drop_overlay"))
			.order(egui::Order::Foreground)
			.anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
			.show(ctx, |ui| {
				egui::Frame::popup(ui.style())
					.fill(egui::Color32::from_black_alpha(200))
					.inner_margin(egui::Margin::symmetric(24, 16))
					.show(ui, |ui| {
						ui.label(
							egui::RichText::new("松开鼠标打开图片")
								.color(egui::Color32::WHITE)
								.size(18.0),
						);
					});
			});
	}
}
//粘贴板粘贴图片逻辑
impl ImageViewer {
	fn paste_from_clipboard(&mut self, ctx: &egui::Context) {
		let mut clipboard = match arboard::Clipboard::new() {
			Ok(c) => c,
			Err(err) => {
				self.status = format!("无法访问剪贴板: {err}");
				return;
			}
		};

		match clipboard.get_image() {
			Ok(img) => {
				let size = [img.width, img.height];
				self.show_rgba(ctx, "clipboard", size, &img.bytes, None);
				self.status = format!("剪贴板图片，尺寸: {}x{}", size[0], size[1]);
			}
			Err(arboard::Error::ContentNotAvailable) => {
				self.status = "剪贴板里没有图片".to_owned();
			}
			Err(err) => {
				self.status = format!("读取剪贴板失败: {err}");
			}
		}
	}
}
//复制图片逻辑
impl ImageViewer {
	fn copy_to_clipboard(&mut self) {
		let Some(src) = self.source.as_ref() else {
			self.status = "没有可复制的图片".to_owned();
			return;
		};

		let rotated = Self::rotated_image(src, self.rotation_deg);
		let (w, h) = rotated.dimensions();
		let img_data = arboard::ImageData {
			width: w as usize,
			height: h as usize,
			bytes: std::borrow::Cow::Owned(rotated.into_raw()),
		};

		let mut clipboard = match arboard::Clipboard::new() {
			Ok(c) => c,
			Err(err) => {
				self.status = format!("无法访问剪贴板: {err}");
				return;
			}
		};

		match clipboard.set_image(img_data) {
			Ok(()) => {
				self.status = format!("已复制图片到剪贴板 ({w}x{h})");
			}
			Err(err) => {
				self.status = format!("复制到剪贴板失败: {err}");
			}
		}
	}
}

impl ImageViewer {
	fn open_file_dialog(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
		let filters: Vec<&str> = self.image_extensions.iter().map(String::as_str).collect();
		let mut dialog = rfd::FileDialog::new();
		if !filters.is_empty() {
			dialog = dialog.add_filter("Images", &filters);
		}
		if let Some(path) = dialog.set_parent(frame).pick_file() {
			self.load_image(ctx, &path);
		}
	}
}
//SVG 尺寸下拉菜单
impl ImageViewer {
	// 当前图片是否为 SVG（按路径缓存，避免每帧都读文件头）
	fn current_is_svg(&mut self) -> bool {
		let Some(path) = self.current_path.as_ref() else {
			return false;
		};
		if let Some((p, v)) = &self.svg_probe {
			if p == path {
				return *v;
			}
		}
		let v = Self::is_svg(path);
		self.svg_probe = Some((path.clone(), v));
		v
	}

	fn show_svg_size_menu(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
		const PRESETS: [f32; 4] = [512.0, 1024.0, 2048.0, 4096.0];
		const MIN_EDGE: f32 = 16.0;
		const MAX_EDGE: f32 = 8192.0; // 太大会吃掉大量内存，也可能超过 GPU 纹理上限

		let Some(path) = self.current_path.clone() else {
			return;
		};
		let mut new_edge: Option<f32> = None;

		egui::containers::menu::MenuButton::new(format!("尺寸: {:.0}px", self.svg_edge))
			.config(
				egui::containers::menu::MenuConfig::new()
					.close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside),
			)
			.ui(ui, |ui| {
				if ui.button("1:1 显示（重置视图）").clicked() {
					self.reset_view();
				}
				ui.separator();
				ui.label("渲染长边");
				for edge in PRESETS {
					let is_cur = (self.svg_edge - edge).abs() < 0.5;
					if ui
						.selectable_label(is_cur, format!("{edge:.0} px"))
						.clicked() && !is_cur
					{
						new_edge = Some(edge);
					}
				}
				ui.separator();
				ui.horizontal(|ui| {
					ui.label("自定义");
					ui.add(
						egui::DragValue::new(&mut self.svg_custom_edge)
							.range(MIN_EDGE..=MAX_EDGE)
							.speed(16.0)
							.max_decimals(0)
							.suffix(" px"),
					);
					if ui.button("应用").clicked() {
						new_edge = Some(self.svg_custom_edge.round().clamp(MIN_EDGE, MAX_EDGE));
					}
				});
			});

		// 在菜单绘制完之后再重新渲染；保留当前旋转角度
		if let Some(edge) = new_edge {
			let rotation = self.rotation_deg;
			self.load_svg(ctx, &path, edge);
			self.rotation_deg = rotation;
		}
	}
}
//菜单栏
impl ImageViewer {
	fn show_top_bar(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
		//egui::TopBottomPanel::top("top_toolbar").show(ctx, |ui| {
		egui::TopBottomPanel::top("top_toolbar")
			.frame(
				egui::Frame::side_top_panel(&ctx.style())
				.inner_margin(egui::Margin::symmetric(0, 2)),
			).show(ctx, |ui| {
			ui.horizontal(|ui| {
				if ui.button("打开图片").clicked() {
					self.open_file_dialog(ctx, frame);
				}

				//ui.separator();
				//if ui.button("粘贴图片").clicked() {
				//	self.paste_from_clipboard(ctx);
				//}

				if self.texture.is_some() {
					ui.separator();
					if self.current_is_svg() {
						self.show_svg_size_menu(ctx, ui);
					} else if ui.button("原始尺寸").clicked() {
						self.reset_view();
					}
					if ui.button("适应窗口").clicked() {
						self.fit_inside(true); // 手动点击时允许放大小图
					}

					ui.separator();
					egui::containers::menu::MenuButton::new("旋转")
						.config(
							egui::containers::menu::MenuConfig::new()
							.close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside),
						).ui(ui, |ui| {
							if ui.button("↺ 逆时针 90°").clicked() {
								self.rotate_by(-90.0);
							}
							if ui.button("↻ 顺时针 90°").clicked() {
								self.rotate_by(90.0);
							}
							if ui.button("⟲ 复原 0°").clicked() {
								self.rotation_deg = 0.0;
							}

							ui.separator();
							ui.horizontal(|ui| {
								ui.label("角度");
								let resp = ui.add(
									egui::DragValue::new(&mut self.rotation_deg)
									.range(0.0..=360.0)
									.speed(1.0)
									.suffix("°"),
								);
								if resp.changed() {
									self.rotation_deg = self.rotation_deg.rem_euclid(360.0);
								}
							});
						});
					ui.separator();
					ui.menu_button("编辑", |ui| {
						let tools = [
							//(None, "浏览（Esc）"),
							(Some(Tool::Rect), "矩形选区（M）"),
							(Some(Tool::Ellipse), "椭圆选区（Shift+M）"),
						];
						for (tool, name) in tools {
							if ui.selectable_label(self.editor.tool == tool, name).clicked() {
								self.editor.set_tool(tool);
								ui.close();
							}
						}
						ui.separator();
						if ui.button("裁剪").clicked() {
							self.open_panel(Panel::Crop);
							ui.close();
						}
						ui.separator();
						if ui.button("绘制图形").clicked() {
							self.open_panel(Panel::Frame);
							ui.close();
						}
						ui.separator();
						if ui.button("删除选区").clicked() {
							self.open_panel(Panel::Erase);
							ui.close();
						}
						ui.separator();
						if ui.button("橡皮擦").clicked() {
							self.open_panel(Panel::Eraser);
							ui.close();
						}
						ui.separator();
						if ui.button("自由画笔").clicked() {
							self.open_panel(Panel::Pencil);
							ui.close();
						}
						ui.separator();
						if ui.add_enabled(self.editor.has_edits(), egui::Button::new("撤销（Ctrl+Z）")).clicked() {
							self.undo_edit(ctx);
							ui.close();
						}
					});
					ui.separator();
					ui.menu_button("底色", |ui| {
						const PRESETS: &[(&str, egui::Color32)] = &[
							("默认", egui::Color32::from_gray(27)),
							("黑", egui::Color32::BLACK),
							("深灰", egui::Color32::from_gray(80)),
							("浅灰", egui::Color32::from_gray(200)),
							("白", egui::Color32::WHITE),
						];

						for (name, color) in PRESETS {
							let label = egui::RichText::new(format!("■ {name}")).color(*color);
							if ui.button(label).clicked() {
								self.bg_color = *color;
							}
						}

						ui.separator();
						ui.menu_button("自定义背景色", |ui| {
							egui::color_picker::color_picker_color32(
								ui,
								&mut self.bg_color,
								egui::color_picker::Alpha::Opaque,
							);
						});
					});
					//ui.separator();
					//if ui.button("另存为").clicked() {
					//	self.save_as_dialog(frame);
					//}
				}

				ui.separator();
				if self.texture.is_none() {
					if ui.button("粘贴图片").clicked() {
						self.paste_from_clipboard(ctx);
					}
				} else {
					egui::containers::menu::MenuButton::new("更多")
					.config(
						egui::containers::menu::MenuConfig::new()
						.close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside),
					)
					.ui(ui, |ui| {
						let has_image = self.texture.is_some();

						if ui.add_enabled(has_image, egui::Button::new("复制图片(Ctrl+C)")).clicked()
						{
							self.copy_to_clipboard();
							ui.close();
						}

						if ui.button("粘贴图片 (Ctrl+V)").clicked() {
							self.paste_from_clipboard(ctx);
							ui.close();
						}

						ui.separator();

						if ui.add_enabled(has_image, egui::Button::new("另存为 (Shift+S)")).clicked()
						{
							self.save_as_dialog(frame);
							ui.close();
						}
					});
					ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
						if ui.button("帮助").clicked() {
							self.show_help = !self.show_help;
						}
					});
				}
			});
		});
	}
}
//底部状态栏
impl ImageViewer {
	fn show_bottom_bar(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
		egui::TopBottomPanel::bottom("bottom_statusbar").show(ctx, |ui| {
			ui.horizontal_wrapped(|ui| {
				ui.label(&self.status);

				if self.texture.is_some() {
					ui.separator();
					ui.label(format!("缩放: {:.0}%", self.zoom * 100.0));
					let label = if self.swap_zoom_modes { "缩放中心：鼠标位置" } else { "缩放中心：画布中心" };
					flat_menu_button(ui, label, |ui| {
						menu_value(ui, &mut self.swap_zoom_modes, false, "以画布为中心位置缩放");
						menu_value(ui, &mut self.swap_zoom_modes, true, "以鼠标位置为中心缩放");
					});
					ui.separator();
					let text = if self.rotation_deg == 0.0 {
						"未旋转".to_owned()
					} else if (self.rotation_deg - 180.0).abs() < 0.01 {
						"旋转180度".to_owned()
					} else if self.rotation_deg < 180.0 {
						format!("顺时针{:.0}度", self.rotation_deg)
					} else {
						format!("逆时针{:.0}度", 360.0 - self.rotation_deg)
					};
					ui.label(text);
					self.show_edit_controls(ctx, ui, frame);
				}
			});
		});
	}
}

// 状态栏里的选区控件：仅在选区模式下显示
impl ImageViewer {
	fn show_edit_controls(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, frame: &eframe::Frame) {
		//if self.editor.tool.is_none() {
		//	return;
		//}
		if self.editor.tool.is_none() || self.panel == Some(Panel::Crop) {
			return;
		}
		let Some(tex_size) = self.texture.as_ref().map(|t| t.size_vec2()) else {
			return;
		};
		let size = editor::view_size(tex_size.x as u32, tex_size.y as u32, self.rotation_deg);
		ui.separator();
		//if self.editor.tool == Some(Tool::Pen) {
		//	ui.label("画笔：按住左键书写");
		//	if self.editor.has_edits() && flat_button(ui, "保存").clicked() {
		//		self.save_as_dialog(frame);
		//	}
		//	return;
		//}
		// 只有矩形/椭圆选区才显示宽高等控件；其他工具只在有编辑时给个保存按钮
		if !matches!(self.editor.tool, Some(Tool::Rect | Tool::Ellipse)) {
			if self.editor.has_edits() && flat_button(ui, "保存").clicked() {
				self.save_as_dialog(frame);
			}
			return;
		}
		//self.editor.options_ui(ui, size, self.rotation_deg);
		//ui.separator();
		let can_crop = self.editor.region().is_some();
		// 裁剪过且没有新选区时显示“保存”，重新框选后变回“裁剪”
		if !can_crop && self.editor.has_edits() {
			if flat_button(ui, "保存").clicked() {
				self.save_as_dialog(frame);
			}
			return;
		} 
		//else if ui.add_enabled_ui(can_crop, |ui| flat_button(ui, "裁剪")).inner.clicked() {
		self.editor.options_ui(ui, size, self.rotation_deg);
		ui.separator();	
		//ui.separator();
		if ui.add_enabled_ui(can_crop, |ui| flat_button(ui, "裁剪")).inner.clicked() {
			self.crop_selection(ctx);
		}
	}
}

//图片显示区
impl ImageViewer {
	fn show_canvas(&mut self, ctx: &egui::Context) {
		//egui::CentralPanel::default().show(ctx, |ui| {
		egui::CentralPanel::default()
			.frame(egui::Frame::central_panel(&ctx.style()).fill(self.bg_color))
			.show(ctx, |ui| {
			let Some(tex_size) = self.texture.as_ref().map(|t| t.size_vec2()) else {
				ui.centered_and_justified(|ui| {
					ui.label("还未打开图片，点击左上角“打开图片”");
				});
				return;
			};

			let canvas_rect = ui.available_rect_before_wrap();
			self.canvas_size = canvas_rect.size();
			if self.pending_fit {
				self.fit_inside(false);
				self.pending_fit = false;
			}
			let resp = ui.allocate_rect(canvas_rect, egui::Sense::click_and_drag());

			//if resp.dragged() {
			//	self.pan += resp.drag_delta();
			//}
			if resp.hovered() || resp.dragged() {
				let browsing = self.editor.tool.is_none();
				let (down, delta) = ui.input(|i| {
					let down = i.pointer.middle_down() || (browsing && i.pointer.primary_down());
					(down, i.pointer.delta())
				});
				if down {
					self.pan += delta;
				}
			}

			if resp.double_clicked() && self.editor.tool.is_none() {
				self.reset_view();
			}

			//缩放逻辑
			let (scroll_y, zoom_delta, pointer_pos) = ui.input(|i| {
				(
					i.smooth_scroll_delta.y, // 普通滚轮（按住 Ctrl 时 egui 会把它清零）
					i.zoom_delta(),          // Ctrl+滚轮 / 触控板捏合，1.0 表示没有缩放
					i.pointer.hover_pos(),
				)
			});

			if resp.hovered() {
				//// 普通滚轮：以画布中心缩放
				//if scroll_y != 0.0 {
				//	let factor = (scroll_y * 0.002).exp();
				//	self.zoom_by_at_center(factor);
				//}

				//// Ctrl+滚轮：以鼠标位置缩放
				//if zoom_delta != 1.0 {
				//	match pointer_pos {
				//		Some(p) => self.zoom_by_at_point(zoom_delta, p, canvas_rect.center()),
				//		None => self.zoom_by_at_center(zoom_delta),
				//	}
				//}
				let wheel_at_cursor = self.swap_zoom_modes;
				let ctrl_at_cursor = !self.swap_zoom_modes;

				// 普通滚轮
				if scroll_y != 0.0 {
					let factor = (scroll_y * 0.002).exp();
					match (wheel_at_cursor, pointer_pos) {
						(true, Some(p)) => self.zoom_by_at_point(factor, p, canvas_rect.center()),
						_ => self.zoom_by_at_center(factor),
					}
				}

				// Ctrl+滚轮
				if zoom_delta != 1.0 {
					match (ctrl_at_cursor, pointer_pos) {
						(true, Some(p)) => self.zoom_by_at_point(zoom_delta, p, canvas_rect.center()),
						_ => self.zoom_by_at_center(zoom_delta),
					}
				}
			}

			let draw_size = tex_size * self.zoom;
			let image_rect =
				egui::Rect::from_center_size(canvas_rect.center() + self.pan, draw_size);

			if let Some(tex) = &self.texture {
				let angle_rad = self.rotation_deg.to_radians();
				egui::Image::new(tex)
					.rotate(angle_rad, egui::Vec2::splat(0.5))
					.paint_at(ui, image_rect);
			}

			let size = editor::view_size(tex_size.x as u32, tex_size.y as u32, self.rotation_deg);
			self.editor.interact(ui, &resp, image_rect.center(), self.zoom, size, self.rotation_deg);
			self.handle_eraser(ui, &resp, image_rect.center());
			self.handle_pen(ui, &resp, image_rect.center());
			self.handle_pick(ui, &resp, image_rect.center());
		});
	}
}
// 快捷键
impl ImageViewer {
	fn handle_shortcuts(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
		// 记录 Ctrl 最近一次按下的时间（必须在下面的 return 之前更新）
		let (now, command_now) = ctx.input(|i| (i.time, i.modifiers.command));
		if command_now {
			self.last_command_time = now;
		}
		let recently_command = now - self.last_command_time < 1.0;

		// 粘贴：egui-winit 会拦截 Ctrl+V 的“按下”事件，所以靠 V 的“松开”事件判断；
		// 剪贴板里是文字时则会收到 Event::Paste
		let (v_released_with_ctrl, v_released_loose, text_paste) = ctx.input(|i| {
			let (mut strict, mut loose, mut text) = (false, false, false);
			for e in &i.events {
				match e {
					egui::Event::Key { key: egui::Key::V, pressed: false, modifiers, .. } => {
						strict |= modifiers.command;
						// 先松开 Ctrl、后松开 V 时，V 松开事件里的修饰键已经是“未按下”
						loose |= modifiers.command || recently_command;
					}
					egui::Event::Paste(_) => text = true,
					_ => {}
				}
			}
			(strict, loose, text)
		});

		// 有文本框获得焦点时不触发其它快捷键，避免按键冲突
		if ctx.wants_keyboard_input() {
			// 文字工具的输入框还没输入内容时，Ctrl+V 仍然粘贴图片（剪贴板是文字时交给输入框）
			if self.editor.editing_empty_text(ctx) && v_released_with_ctrl && !text_paste {
				self.paste_from_clipboard(ctx);
			}
			return;
		}
		if v_released_loose || text_paste {
			self.paste_from_clipboard(ctx);
		}

		let copy_pressed = ctx.input(|i| {
			i.events.iter().any(|e| match e {
				egui::Event::Copy => true,
				egui::Event::Key {
					key: egui::Key::C,
					pressed: true,
					modifiers,
					..
				} => modifiers.command || modifiers.ctrl,
				_ => false,
			})
		});

		if copy_pressed {
			self.copy_to_clipboard();
		}

		if ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Cut))) {
			self.crop_selection(ctx);
		}
		if !self.show_help && ctx.input(|i| i.key_pressed(Key::Escape)) {
			self.editor.cancel();
		}

		let mut triggered = Vec::new();
		ctx.input_mut(|i| {
			for (shortcut, action) in SHORTCUTS {
				if i.consume_shortcut(shortcut) {
					triggered.push(*action);
				}
			}
		});

		for action in triggered {
			self.perform(ctx, action, frame);
		}
	}
	// 所有动作的统一入口：快捷键、工具栏按钮都可以调用它
	fn perform(&mut self, ctx: &egui::Context, action: Action, frame: &mut eframe::Frame) {
		match action {
			Action::Open => self.open_file_dialog(ctx, frame),
			Action::SaveAs => self.save_as_dialog(frame),
			Action::Copy => self.copy_to_clipboard(),
			Action::Paste => self.paste_from_clipboard(ctx),
			Action::RotateCw => self.rotate_by(90.0),
			Action::RotateCcw => self.rotate_by(-90.0),
			Action::ActualSize => self.reset_view(),
			Action::FullResolution => self.set_full_resolution(ctx),
			Action::FitWindow => self.fit_inside(true),
			Action::FitWidth => self.fit_to(FitMode::Width),
			Action::FitHeight => self.fit_to(FitMode::Height),
			Action::Prev => self.navigate(ctx, -1),
			Action::Next => self.navigate(ctx, 1),
			Action::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
			Action::SelectRect => self.editor.set_tool(Some(Tool::Rect)),
			Action::SelectEllipse => self.editor.set_tool(Some(Tool::Ellipse)),
			//Action::SelectRect | Action::SelectEllipse => {
			//	let tool = if matches!(action, Action::SelectRect) { Tool::Rect } else { Tool::Ellipse };
			//	self.editor.set_tool(Some(tool));
			//}
			Action::Undo => self.undo_edit(ctx),
			Action::DrawFrame => self.draw_frame_selection(ctx),
			Action::Erase => self.erase_selection(ctx),
			// 快捷键直接进入工具，不弹浮窗
			Action::Eraser => {
				self.panel = None;
				self.editor.set_tool(Some(Tool::Eraser));
			}
			Action::Pencil => {
				self.panel = None;
				self.editor.set_tool(Some(Tool::Pen));
			}
		}
	}
}
//左右快捷键逻辑
impl ImageViewer {
	/// step = 1 下一张，-1 上一张；在当前图片所在文件夹里循环
	fn navigate(&mut self, ctx: &egui::Context, step: isize) {
		let Some(cur) = self.current_path.clone() else {
			self.status = "剪贴板图片没有所在文件夹".to_owned();
			return;
		};

		// 命令行传相对路径时 parent() 可能是空串
		let dir = match cur.parent() {
			Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
			_ => PathBuf::from("."),
		};

		let rd = match std::fs::read_dir(&dir) {
			Ok(rd) => rd,
			Err(err) => {
				self.status = format!("无法读取文件夹: {err}");
				return;
			}
		};

		let mut files: Vec<PathBuf> = rd
			.filter_map(|e| e.ok())
			.map(|e| e.path())
			.filter(|p| {
				p.is_file()
					&& p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
						self.image_extensions.iter().any(|x| x.eq_ignore_ascii_case(e))
					})
			})
			.collect();
		files.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));

		let n = files.len() as isize;
		if n < 2 {
			self.status = "文件夹里只有这一张图片".to_owned();
			return;
		}

		// 按文件名找当前位置（避免相对路径和绝对路径对不上）
		let idx = files
			.iter()
			.position(|p| p.file_name() == cur.file_name())
			.unwrap_or(0) as isize;

		// 遇到打不开的文件就跳过，继续找下一张
		for k in 1..n {
			let i = (idx + step * k).rem_euclid(n) as usize;
			let target = &files[i];
			self.load_image(ctx, target);
			if self.current_path.as_deref() == Some(target.as_path()) {
				self.status = format!("{}/{}  {}", i + 1, n, self.status);
				break;
			}
		}
	}
}
// 编辑功能与查看器的衔接（算法在 editor.rs）
impl ImageViewer {
	fn crop_selection(&mut self, ctx: &egui::Context) {
		if self.anim.as_ref().is_some_and(|a| a.loading || a.frames.len() > 1) {
			self.status = "暂不支持编辑动图".to_owned();
			return;
		}
		let Some(src) = self.source.as_ref() else {
			return;
		};
		let view = Self::rotated_image(src, self.rotation_deg);
		let Some((out, r)) = self.editor.crop(&view, src.clone(), self.rotation_deg) else {
			self.status = "请先框选区域（M 矩形，Shift+M 椭圆）".to_owned();
			return;
		};
		// 让保留下来的部分停在屏幕原位置
		let old_center = egui::vec2(view.width() as f32, view.height() as f32) / 2.0;
		let new_center = egui::vec2(r.x as f32 + r.w as f32 / 2.0, r.y as f32 + r.h as f32 / 2.0);
		self.pan += (new_center - old_center) * self.zoom;
		self.status = format!("已裁剪: {}x{}（Ctrl+Z 撤销）", r.w, r.h);
		if self.downscaled {
			self.status.push_str("，注意：基于缩小版，原分辨率请撤销后按 Shift+A");
		}
		self.rotation_deg = 0.0; // 旋转已经写进像素
		self.set_pixels(ctx, out);
	}

	fn draw_frame_selection(&mut self, ctx: &egui::Context) {
		if self.anim.as_ref().is_some_and(|a| a.loading || a.frames.len() > 1) {
			self.status = "暂不支持编辑动图".to_owned();
			return;
		}
		let Some(src) = self.source.as_ref() else {
			return;
		};
		let view = Self::rotated_image(src, self.rotation_deg);
		let Some(out) = self.editor.draw_frame(view, src.clone(), self.rotation_deg) else {
			self.status = if self.editor.tool == Some(Tool::Text) {
				"请先点击图片并输入文字".to_owned()
			} else {
				"请先框选区域（M 矩形，Shift+M 椭圆）".to_owned()
			};
			return;
		};
		self.status = "已绘制（Ctrl+Z 撤销）".to_owned();
		self.rotation_deg = 0.0; // 旋转已经写进像素
		self.set_pixels(ctx, out);
	}
	fn erase_selection(&mut self, ctx: &egui::Context) {
		if self.anim.as_ref().is_some_and(|a| a.loading || a.frames.len() > 1) {
			self.status = "暂不支持编辑动图".to_owned();
			return;
		}
		let Some(src) = self.source.as_ref() else {
			return;
		};
		let view = Self::rotated_image(src, self.rotation_deg);
		let Some(out) = self.editor.erase(view, src.clone(), self.rotation_deg) else {
			self.status = "请先框选区域".to_owned();
			return;
		};
		self.status = "已删除选区内容（Ctrl+Z 撤销）".to_owned();
		self.rotation_deg = 0.0;
		self.set_pixels(ctx, out);
	}

	fn undo_edit(&mut self, ctx: &egui::Context) {
		let Some(src) = self.source.as_mut() else {
			return;
		};
		match self.editor.undo(src) {
			None => self.status = "没有可撤销的操作".to_owned(),
			Some(Undone::Patched(area)) => {
				if let Some(r) = area {
					self.upload_region(r);
				}
				self.status = "已撤销".to_owned();
				ctx.request_repaint();
			}
			Some(Undone::Full(img, rotation)) => {
				self.rotation_deg = rotation;
				if self.source.as_ref().map(|s| s.dimensions()) != Some(img.dimensions()) {
					self.pan = egui::Vec2::ZERO;
				}
				self.status = format!("已撤销，尺寸: {}x{}", img.width(), img.height());
				self.set_pixels(ctx, img);
			}
		}
	}

	// 只替换像素和纹理，保留缩放、路径和编辑历史
	fn set_pixels(&mut self, ctx: &egui::Context, img: image::RgbaImage) {
		let size = [img.width() as usize, img.height() as usize];
		let ci = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
		if let Some(tex) = self.texture.as_mut() {
			tex.set(ci, egui::TextureOptions::LINEAR);
		}
		self.anim = None;
		self.source = Some(img);
		ctx.request_repaint();
	}
}
// 浮窗管理：同一时间最多打开一个
impl ImageViewer {
	/// 打开浮窗（自动关掉其他浮窗），并切到它需要的编辑工具
	fn open_panel(&mut self, panel: Panel) {
		self.panel = Some(panel);
		match panel {
			Panel::Eraser => self.editor.set_tool(Some(Tool::Eraser)),
			Panel::Pencil => self.editor.set_tool(Some(Tool::Pen)),
			// 裁剪和删除只支持矩形、椭圆选区
			Panel::Crop | Panel::Erase => self.editor.ensure_shape_tool(),
			// 绘制图形还支持直线、箭头、文字
			Panel::Frame => {
				if !matches!(self.editor.tool, Some(Tool::Rect | Tool::Ellipse | Tool::Line | Tool::Arrow | Tool::Text)) {
					self.editor.set_tool(Some(Tool::Rect));
				}
			}
		}
	}

	/// 这个浮窗现在该不该显示；工具不对（比如按 Esc 退出了）或没有图片时顺手关掉
	fn panel_active(&mut self, panel: Panel, tool_ok: bool) -> bool {
		if self.panel != Some(panel) {
			return false;
		}
		if !tool_ok || self.texture.is_none() {
			self.panel = None;
			return false;
		}
		true
	}
}

// 画框参数窗口
impl ImageViewer {
	fn show_pen_window(&mut self, ctx: &egui::Context) {
		if !self.panel_active(Panel::Frame, self.editor.tool.is_some()) {
			return;
		}
		let mut open = true;
		let frame = egui::Frame::window(&ctx.style())
			.inner_margin(egui::Margin::symmetric(14, 6)) // 左右 14，上下 6
			.corner_radius(10);

		egui::Window::new(egui::RichText::new("绘制图形").size(15.0))
			.open(&mut open)
			.frame(frame)
			.collapsible(false)
			.resizable(false)
			.default_pos([20.0, 60.0])
			.show(ctx, |ui| {
				ui.set_width(220.0);
				ui.add_space(4.0);
				self.editor.pen_ui(ui);
				ui.add_space(12.0);

				//let can_draw = self.editor.region().is_some();
				let can_draw = self.editor.has_shape();
				let text = egui::RichText::new("绘制").color(egui::Color32::WHITE);
				let button = egui::Button::new(text)
					.fill(egui::Color32::from_rgb(0, 110, 200))
					.corner_radius(6);
				// add_sized 会让文字在按钮内居中
				let clicked = ui
					.add_enabled_ui(can_draw, |ui| ui.add_sized([ui.available_width(), 32.0], button))
					.inner
					.clicked();
				if clicked {
					self.draw_frame_selection(ctx);
				}

				// 提示文字始终占位，避免窗口高度跳动
				ui.vertical_centered(|ui| {
					let tip = if can_draw { "Ctrl+Z 可撤销" } else { "请先在图片上框选区域" };
					ui.weak(tip);
				});
				ui.add_space(4.0);
			});
		if !open {
			self.panel = None;
		}
	}
}
// 通栏主按钮，返回是否被点击
fn primary_button(ui: &mut egui::Ui, enabled: bool, label: &str) -> bool {
	let text = egui::RichText::new(label).color(egui::Color32::WHITE);
	let button = egui::Button::new(text)
		.fill(egui::Color32::from_rgb(0, 110, 200))
		.corner_radius(6);
	ui.add_enabled_ui(enabled, |ui| ui.add_sized([ui.available_width(), 32.0], button))
		.inner
		.clicked()
}
//裁剪窗口
impl ImageViewer {
	fn show_crop_window(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
		// 按 Esc 等方式退出选区模式后，浮窗状态一并清掉
		if !self.panel_active(Panel::Crop, self.editor.tool.is_some()) {
			return;
		}
		let Some(tex_size) = self.texture.as_ref().map(|t| t.size_vec2()) else {
			return;
		};
		let size = editor::view_size(tex_size.x as u32, tex_size.y as u32, self.rotation_deg);
		let style = egui::Frame::window(&ctx.style())
			.inner_margin(egui::Margin::symmetric(14, 6))
			.corner_radius(10);
		let mut open = true;

		egui::Window::new(egui::RichText::new("裁剪").size(15.0))
			.open(&mut open)
			.frame(style)
			.collapsible(false)
			.resizable(false)
			.default_pos([20.0, 60.0])
			.show(ctx, |ui| {
				ui.set_width(220.0);
				ui.add_space(4.0);
				self.editor.shape_ui(ui);
				ui.add_space(6.0);
				ui.weak("尺寸");
				ui.horizontal_wrapped(|ui| self.editor.options_ui(ui, size, self.rotation_deg));
				ui.add_space(12.0);

				let can_crop = self.editor.region().is_some();
				if primary_button(ui, can_crop, "裁剪  (Ctrl+X)") {
					self.crop_selection(ctx);
				}
				if self.editor.has_edits() {
					ui.add_space(4.0);
					ui.vertical_centered(|ui| {
						if ui.button("保存").clicked() {
							self.save_as_dialog(frame);
						}
					});
				}
				ui.add_space(4.0);
			});
		if !open {
			self.panel = None;
		}
	}
}
// 删除选区参数窗口
impl ImageViewer {
	fn show_erase_window(&mut self, ctx: &egui::Context) {
		if !self.panel_active(Panel::Erase, self.editor.tool.is_some()) {
			return;
		}
		let style = egui::Frame::window(&ctx.style())
			.inner_margin(egui::Margin::symmetric(14, 6))
			.corner_radius(10);
		let mut open = true;

		egui::Window::new(egui::RichText::new("删除选区").size(15.0))
			.open(&mut open)
			.frame(style)
			.collapsible(false)
			.resizable(false)
			.default_pos([20.0, 60.0])
			.show(ctx, |ui| {
				ui.set_width(220.0);
				ui.add_space(4.0);
				self.editor.shape_ui(ui);
				ui.add_space(6.0);
				ui.weak("填充方式");
				self.editor.fill_ui(ui);
				ui.add_space(12.0);

				let can_erase = self.editor.region().is_some();
				if primary_button(ui, can_erase, "删除  (Delete)") {
					self.erase_selection(ctx);
				}
				ui.vertical_centered(|ui| {
					let tip = if can_erase { "Ctrl+Z 可撤销" } else { "请先在图片上框选区域" };
					ui.weak(tip);
				});
				ui.add_space(4.0);
			});
		if !open {
			self.panel = None;
		}
	}
}
//橡皮擦逻辑
impl ImageViewer {
	fn handle_eraser(&mut self, ui: &egui::Ui, resp: &egui::Response, center: egui::Pos2) {
		if self.editor.tool != Some(Tool::Eraser) || self.editor.picking.is_some() {
			return;
		}
		let (pressed, down, pointer) = ui.input(|i| {
			(i.pointer.primary_pressed(), i.pointer.primary_down(), i.pointer.latest_pos())
		});
		let (Some(src), Some(p)) = (self.source.as_ref(), pointer) else {
			self.editor.brush_end();
			return;
		};
		let size = editor::view_size(src.width(), src.height(), self.rotation_deg);
		let pos = ((p - (center - size * self.zoom / 2.0)) / self.zoom).to_pos2();

		// 画出橡皮的范围
		if resp.hovered() {
			let radius = self.editor.brush_size as f32 / 2.0 * self.zoom;
			let painter = ui.painter_at(resp.rect);
			for (width, color) in [(3.0_f32, egui::Color32::BLACK), (1.0_f32, egui::Color32::WHITE)] {
				let stroke = egui::Stroke::new(width, color);
				match self.editor.brush_shape {
					BrushShape::Circle => {
						painter.circle_stroke(p, radius, stroke);
					}
					BrushShape::Square => {
						let r = egui::Rect::from_center_size(p, egui::Vec2::splat(radius * 2.0));
						painter.rect_stroke(r, 0.0, stroke, egui::StrokeKind::Middle);
					}
				}
			}
			ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
		}

		if pressed && resp.hovered() {
			if self.anim.as_ref().is_some_and(|a| a.loading || a.frames.len() > 1) {
				self.status = "暂不支持编辑动图".to_owned();
				return;
			}
			if editor::is_identity(self.rotation_deg) {
				// 没有旋转：直接在原图上擦，只保存碰到的小块
				self.editor.brush_begin(src, None, pos);
			} else {
				let before = src.clone();
				let view = Self::rotated_image(src, self.rotation_deg);
				self.editor.brush_begin(&view, Some((before, self.rotation_deg)), pos);
				self.rotation_deg = 0.0;
				self.set_pixels(ui.ctx(), view);
			}
		}
		if !down {
			self.editor.brush_end();
			return;
		}
		if !self.editor.stroking() || (!pressed && ui.input(|i| i.pointer.delta()) == egui::Vec2::ZERO) {
			return;
		}
		let Some(img) = self.source.as_mut() else {
			return;
		};
		if let (Some(r), Some(tex)) = (self.editor.brush_move(img, pos), self.texture.as_mut()) {
			let part = image::imageops::crop_imm(img, r.x, r.y, r.w, r.h).to_image();
			let ci = egui::ColorImage::from_rgba_unmultiplied([r.w as usize, r.h as usize], part.as_raw());
			tex.set_partial([r.x as usize, r.y as usize], ci, egui::TextureOptions::LINEAR);
		}
	}
}
// 屏幕上的点 v（视图像素坐标）对应的原图像素颜色；落在旋转后的空白处时为 None
fn pixel_at(src: &image::RgbaImage, v: egui::Vec2, size: egui::Vec2, deg: f32) -> Option<[u8; 4]> {
	let (sin, cos) = deg.rem_euclid(360.0).to_radians().sin_cos();
	let (dx, dy) = (v.x - size.x / 2.0, v.y - size.y / 2.0);
	let sx = cos * dx + sin * dy + src.width() as f32 / 2.0;
	let sy = -sin * dx + cos * dy + src.height() as f32 / 2.0;
	(sx >= 0.0 && sy >= 0.0 && sx < src.width() as f32 && sy < src.height() as f32)
		.then(|| src.get_pixel(sx as u32, sy as u32).0)
}

// 吸管取色
impl ImageViewer {
	fn handle_pick(&mut self, ui: &egui::Ui, resp: &egui::Response, center: egui::Pos2) {
		let Some(target) = self.editor.picking else {
			return;
		};
		// 对应的浮窗被关掉了就退出取色
		let window_open = match target {
			PickTarget::Pen => matches!(self.panel, Some(Panel::Frame | Panel::Pencil)),
			PickTarget::Fill => matches!(self.panel, Some(Panel::Erase | Panel::Eraser)),
		};
		if !window_open {
			self.editor.picking = None;
			return;
		}
		let Some(src) = self.source.as_ref() else {
			return;
		};
		let Some(p) = ui.input(|i| i.pointer.latest_pos()).filter(|_| resp.hovered()) else {
			return;
		};
		ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);

		let size = editor::view_size(src.width(), src.height(), self.rotation_deg);
		let v = (p - (center - size * self.zoom / 2.0)) / self.zoom;
		let Some(rgba) = pixel_at(src, v, size, self.rotation_deg) else {
			return;
		};

		// 光标旁的颜色预览
		let painter = ui.painter_at(resp.rect);
		let label = if rgba[3] == 0 {
			"透明".to_owned()
		} else {
			format!("#{:02X}{:02X}{:02X}", rgba[0], rgba[1], rgba[2])
		};
		let swatch = egui::Rect::from_min_size(p + egui::vec2(16.0, 16.0), egui::Vec2::splat(22.0));
		let label_bg = egui::Rect::from_min_size(swatch.right_top() + egui::vec2(4.0, 0.0), egui::vec2(72.0, 22.0));
		painter.rect_filled(label_bg, 4.0, egui::Color32::from_black_alpha(190));
		painter.text(label_bg.center(), egui::Align2::CENTER_CENTER, label, egui::FontId::proportional(13.0), egui::Color32::WHITE);
		painter.rect_filled(swatch, 3.0, egui::Color32::GRAY); // 透明色的底
		let [r, g, b, a] = rgba;
		painter.rect_filled(swatch, 3.0, egui::Color32::from_rgba_unmultiplied(r, g, b, a));
		painter.rect_stroke(swatch, 3.0, egui::Stroke::new(1.5_f32, egui::Color32::WHITE), egui::StrokeKind::Outside);

		if resp.clicked() {
			self.editor.set_picked(rgba);
		}
	}
}

// 画笔：手写笔画
impl ImageViewer {
	// 把 source 里某块区域同步到纹理
	fn upload_region(&mut self, r: editor::Region) {
		if let (Some(img), Some(tex)) = (self.source.as_ref(), self.texture.as_mut()) {
			let part = image::imageops::crop_imm(img, r.x, r.y, r.w, r.h).to_image();
			let ci = egui::ColorImage::from_rgba_unmultiplied([r.w as usize, r.h as usize], part.as_raw());
			tex.set_partial([r.x as usize, r.y as usize], ci, egui::TextureOptions::LINEAR);
		}
	}

	fn finish_pen_stroke(&mut self) {
		let Some(img) = self.source.as_mut() else {
			return;
		};
		if let Some(r) = self.editor.pen_finish(img) {
			self.upload_region(r);
		}
	}

	fn handle_pen(&mut self, ui: &egui::Ui, resp: &egui::Response, center: egui::Pos2) {
		if self.editor.tool != Some(Tool::Pen) || self.editor.picking.is_some() {
			return;
		}
		let (pressed, down, pointer) = ui.input(|i| {
			(i.pointer.primary_pressed(), i.pointer.primary_down(), i.pointer.latest_pos())
		});
		let (Some(src), Some(p)) = (self.source.as_ref(), pointer) else {
			self.finish_pen_stroke();
			return;
		};
		let size = editor::view_size(src.width(), src.height(), self.rotation_deg);
		let pos = ((p - (center - size * self.zoom / 2.0)) / self.zoom).to_pos2();

		// 画笔范围预览
		if resp.hovered() {
			let radius = (self.editor.pen_width() as f32 / 2.0 * self.zoom).max(2.0);
			let painter = ui.painter_at(resp.rect);
			painter.circle_stroke(p, radius, egui::Stroke::new(3.0_f32, egui::Color32::BLACK));
			painter.circle_stroke(p, radius, egui::Stroke::new(1.0_f32, egui::Color32::WHITE));
			ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
		}

		if pressed && resp.hovered() {
			if self.anim.as_ref().is_some_and(|a| a.loading || a.frames.len() > 1) {
				self.status = "暂不支持编辑动图".to_owned();
				return;
			}
			if editor::is_identity(self.rotation_deg) {
				// 没有旋转：直接在原图上画，只保存碰到的小块
				let Some(img) = self.source.as_mut() else {
					return;
				};
				if let Some(r) = self.editor.pen_begin(img, None, pos) {
					self.upload_region(r);
				}
			} else {
				let before = src.clone();
				let mut view = Self::rotated_image(src, self.rotation_deg);
				self.editor.pen_begin(&mut view, Some((before, self.rotation_deg)), pos);
				self.rotation_deg = 0.0; // 旋转已经写进像素
				self.set_pixels(ui.ctx(), view);
			}
			self.status = "手写中（Ctrl+Z 撤销一笔）".to_owned();
			return;
		}
		if !self.editor.pen_stroking() {
			return;
		}
		if !down {
			self.finish_pen_stroke();
		} else if ui.input(|i| i.pointer.delta()) != egui::Vec2::ZERO {
			let Some(img) = self.source.as_mut() else {
				return;
			};
			if let Some(r) = self.editor.pen_move(img, pos) {
				self.upload_region(r);
			}
		}
	}
}

// 画笔参数窗口
impl ImageViewer {
	fn show_pencil_window(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
		if !self.panel_active(Panel::Pencil, self.editor.tool == Some(Tool::Pen)) {
			return;
		}
		let style = egui::Frame::window(&ctx.style())
			.inner_margin(egui::Margin::symmetric(14, 6))
			.corner_radius(10);
		let mut open = true;

		egui::Window::new(egui::RichText::new("画笔").size(15.0))
			.open(&mut open)
			.frame(style)
			.collapsible(false)
			.resizable(false)
			.default_pos([20.0, 60.0])
			.show(ctx, |ui| {
				ui.set_width(220.0);
				ui.add_space(4.0);
				self.editor.pen_style_ui(ui);
				ui.add_space(8.0);
				ui.vertical_centered(|ui| {
					ui.weak("按住左键书写，Ctrl+Z 撤销一笔");
					if self.editor.has_edits() && ui.button("另存为…").clicked() {
						self.save_as_dialog(frame);
					}
				});
				ui.add_space(4.0);
			});
		if !open {
			self.panel = None;
		}
	}
}

// 橡皮擦参数窗口
impl ImageViewer {
	fn show_eraser_window(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
		if !self.panel_active(Panel::Eraser, self.editor.tool == Some(Tool::Eraser)) {
			return;
		}
		let style = egui::Frame::window(&ctx.style())
			.inner_margin(egui::Margin::symmetric(14, 6))
			.corner_radius(10);
		let mut open = true;

		egui::Window::new(egui::RichText::new("橡皮擦").size(15.0))
			.open(&mut open)
			.frame(style)
			.collapsible(false)
			.resizable(false)
			.default_pos([20.0, 60.0])
			.show(ctx, |ui| {
				ui.set_width(220.0);
				ui.add_space(4.0);
				self.editor.brush_ui(ui);
				ui.add_space(6.0);
				ui.weak("填充方式");
				self.editor.fill_ui(ui);
				ui.add_space(8.0);
				ui.vertical_centered(|ui| {
					ui.weak("按住左键涂抹，Ctrl+Z 撤销一笔");
					if self.editor.has_edits() && ui.button("另存").clicked() {
						self.save_as_dialog(frame);
					}
				});
				ui.add_space(4.0);
			});
		if !open {
			self.panel = None;
		}
	}
}

impl eframe::App for ImageViewer {
	fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
		self.handle_shortcuts(ctx, frame);
		// 文字输入框按了 Enter：把文字写进图片
		if self.editor.take_text_commit() {
			self.draw_frame_selection(ctx);
		}
		self.advance_animation(ctx);
		self.handle_dropped_files(ctx);
		self.show_top_bar(ctx, frame);
		self.show_bottom_bar(ctx, frame);
		self.show_canvas(ctx);
		self.show_drag_overlay(ctx);
		self.show_help_window(ctx);
		self.show_pen_window(ctx);
		self.show_crop_window(ctx, frame);
		self.show_erase_window(ctx);
		self.show_eraser_window(ctx, frame);
		self.show_pencil_window(ctx, frame);
	}
}

fn main() -> eframe::Result {
	let initial_path = std::env::args_os().nth(1).map(PathBuf::from);
	let options = eframe::NativeOptions {
		//renderer: eframe::Renderer::Wgpu,
		viewport: egui::ViewportBuilder::default()
			.with_inner_size([800.0, 900.0])
			.with_position([300.0, 30.0])
			.with_icon(load_icon(include_bytes!("../assets/icon.png")))
			.with_app_id("qingkan"),
		..Default::default()
	};
	eframe::run_native(
		"轻看·图片查看器",
		options,
		Box::new(move |cc| {
			setup_fonts(&cc.egui_ctx, editor::FONT_DATA);
			Ok(Box::new(ImageViewer::with_initial_path(&cc.egui_ctx, initial_path)))
		}),
	)
}

//帮助窗口
const HELP_KEYS: &[(&str, &str)] = &[
	("Ctrl+O", "打开图片"),
	("Shift+S", "另存为"),
	("Ctrl+C", "复制当前图片到剪贴板"),
	("Ctrl+V", "从剪贴板粘贴图片"),
	("R", "顺时针旋转 90°"),
	("Shift+R", "逆时针旋转 90°"),
	("A", "原始尺寸（100%）"),
	("Shift+A", "以完整分辨率显示（大图默认会缩小显示）"),
	("F", "适应窗口"),
	("Ctrl+W", "适应宽度"),
	("Ctrl+H", "适应高度"),
	("左方向键", "上一张（在当前文件夹内循环）"),
	("右方向键", "下一张（在当前文件夹内循环）"),
	("M", "矩形选区"),
	("Shift+M", "椭圆选区"),
	("Ctrl+X", "裁剪到选区"),
	("B", "在选区内画框 / 确认直线、箭头"),
	("Delete", "删除选区内容"),
	("E", "橡皮擦"),
	("P", "画笔"),
	("Ctrl+Z", "撤销编辑"),
	("Esc", "取消吸管 / 选区 / 直线 / 箭头 / 文字，再按退出编辑工具"),
	("Q", "退出程序"),
];

const HELP_MOUSE: &[(&str, &str)] = &[
	("左键拖动", "平移图片（浏览模式）"),
	("中键拖动", "平移图片（编辑工具下也可用）"),
	("选区模式", "左键框选；拖边角缩放，拖内部移动"),
	("直线 / 箭头", "左键拖出直线或箭头；拖两端调整，拖中间移动，按 B 确认"),
	("文字", "点击图片放文字框并输入；Enter 写入，Esc 取消，拖左侧圆点移动"),
	("画笔 / 橡皮擦", "按住左键书写 / 涂抹，Ctrl+Z 撤销一笔"),
	("吸管取色", "点击图片取色，Esc 取消"),
	("双击", "恢复原始尺寸（浏览模式）"),
	("滚轮", "缩放（中心由状态栏的“缩放中心”决定）"),
	("Ctrl+滚轮", "缩放（与滚轮相反的缩放中心）"),
	("触控板捏合", "缩放"),
	("拖入文件", "把图片文件拖进窗口即可打开"),
];

impl ImageViewer {
	fn show_help_window(&mut self, ctx: &egui::Context) {
		if !self.show_help {
			return;
		}
		// Esc 关闭
		if ctx.input(|i| i.key_pressed(Key::Escape)) {
			self.show_help = false;
			return;
		}

		let mut open = true;
		// 最大高度：可用区域的 80%，再扣掉标题栏和底部提示占的位置
		let max_h = (ctx.available_rect().height() * 0.8 - 80.0).max(160.0);
		egui::Window::new("帮助 · 快捷键与操作")
			.open(&mut open) // 右上角的 × 按钮
			.collapsible(false)
			.resizable(false)
			.anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
			.show(ctx, |ui| {
				egui::ScrollArea::vertical().max_height(max_h).show(ui, |ui| {
					Self::help_section(ui, "键盘快捷键", "help_keys", HELP_KEYS);
					ui.add_space(10.0);
					Self::help_section(ui, "鼠标操作", "help_mouse", HELP_MOUSE);
				});
				ui.add_space(8.0);
				ui.weak("按 Esc 关闭此窗口");
			});
		if !open {
			self.show_help = false;
		}
	}

	fn help_section(ui: &mut egui::Ui, title: &str, grid_id: &str, rows: &[(&str, &str)]) {
		ui.label(egui::RichText::new(title).heading());
		ui.add_space(4.0);
		egui::Grid::new(grid_id)
			.num_columns(2)
			.spacing([24.0, 6.0])
			.striped(true)
			.show(ui, |ui| {
				for (key, desc) in rows {
					ui.label(egui::RichText::new(*key).strong());
					ui.label(*desc);
					ui.end_row();
				}
			});
	}
}
