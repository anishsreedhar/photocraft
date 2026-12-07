//! The Channels panel's view of an RGB document's colour channels draws on the GPU canvas (`channel_view::gpu_pick`):
//! the shader picks the shown channels out of the composite texture, so switching channels or editing with one channel
//! shown needs no CPU composite. Its pixels are the CPU channel view's. Skips when there is no GPU adapter.

use photocraft_color::{ColorMode, PixelFormat, SampleType};
use photocraft_doc::{Document, Layer, LayerContent, Size};
use photocraft_engine::channel_cmds::ChannelView;
use photocraft_geom::Rect;
use photocraft_raster::Surface;
use photocraft_ui_egui::channel_view::{self, Look};
use photocraft_ui_egui::gpu_canvas::{self, GpuCanvas, ViewParams};

use photocraft_testkit::gpu_lock;

const W: u32 = 24;
const H: u32 = 8;

/// Blocks of distinct colours, some half transparent and one empty, so the flattening onto white shows too.
fn document(depth: SampleType) -> Document {
    let mut d = Document::new("channels", Size::new(W, H), ColorMode::Rgb, depth);
    let mut s = Surface::new(PixelFormat::new(ColorMode::Rgb, depth, true));
    let blocks: [[f32; 4]; 6] =
        [[0.9, 0.2, 0.1, 1.0], [0.1, 0.7, 0.3, 1.0], [0.2, 0.3, 0.8, 1.0], [0.6, 0.5, 0.4, 0.5], [0.95, 0.9, 0.05, 1.0], [0.0, 0.0, 0.0, 0.0]];
    for (i, c) in blocks.iter().enumerate() {
        s.fill_rect(Rect::new(i as i32 * 4, 0, i as i32 * 4 + 4, H as i32), c);
    }
    d.layers.push(Layer::new("blocks", LayerContent::Raster(s)));
    d
}

fn view(shown: [bool; 3]) -> ChannelView {
    let mut v = ChannelView::default();
    for (k, on) in shown.into_iter().enumerate() {
        v.set_color_visible(k, on);
    }
    v
}

#[test]
fn a_gpu_channel_view_shows_the_cpu_channel_views_pixels() {
    let _gpu = gpu_lock();
    let Ok(rs) =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| egui_kittest::wgpu::create_render_state(gpu_canvas::wgpu_setup(), Default::default())))
    else {
        eprintln!("skipping: no GPU adapter");
        return;
    };
    let gpu = GpuCanvas::new(&rs);
    let renderer = egui_kittest::wgpu::WgpuTestRenderer::from_render_state(rs);
    let mut harness = egui_kittest::Harness::builder().with_size(egui::vec2(W as f32, H as f32)).with_pixels_per_point(1.0).renderer(renderer).build_ui_state(
        |ui, params: &mut ViewParams| {
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(W as f32, H as f32));
            GpuCanvas::paint(&ui.painter().with_clip_rect(rect), rect, *params);
        },
        ViewParams {
            doc: 1,
            doc_size: [W, H],
            zoom: 1.0,
            center: [W as f32 / 2.0, H as f32 / 2.0],
            rotation: 0.0,
            view_key: 1,
            display: 0,
            output: 0,
            hdr: None,
            channels: None,
        },
    );
    for depth in [SampleType::U8, SampleType::U16] {
        let doc = document(depth);
        gpu.upload_buffer_full(1, &photocraft_compose::render(&doc, doc.bounds()), depth);
        for (shown, in_color) in [([true, false, false], false), ([false, true, false], false), ([true, false, true], false), ([false, false, true], true)] {
            let v = view(shown);
            let look = Look { in_color, ..Look::default() };
            let pick = channel_view::gpu_pick(&doc, &v, look);
            assert!(pick.is_some(), "{depth:?} {shown:?}: colour channels alone draw on the GPU");
            harness.state_mut().channels = pick;
            harness.run_steps(1);
            let image = harness.render().expect("render");
            let cpu = channel_view::render(&doc, &v, doc.bounds(), 1, look, None).expect("a channel view");
            for (i, want) in cpu.iter().enumerate() {
                let (x, y) = (i as u32 % W, i as u32 / W);
                let got = image.get_pixel(x, y).0;
                let off = (0..3).map(|c| (i32::from(got[c]) - i32::from(want[c])).abs()).max().unwrap_or(0);
                assert!(off <= 1, "{depth:?} {shown:?} in colour {in_color}: ({x}, {y}) GPU {got:?}, CPU {want:?}");
            }
        }
    }
}

/// What the shader cannot pick out of the composite stays on the CPU: an alpha channel shown with a colour channel.
#[test]
fn an_alpha_channel_over_a_colour_channel_stays_on_the_cpu() {
    let mut doc = document(SampleType::U8);
    doc.channels.push(photocraft_doc::AlphaChannel::new("Alpha 1", Surface::new(PixelFormat::new(ColorMode::Grayscale, SampleType::U8, false))));
    let mut v = view([true, false, false]);
    assert!(channel_view::gpu_pick(&doc, &v, Look::default()).is_some());
    v.set_alpha_visible(0, true);
    assert!(channel_view::gpu_pick(&doc, &v, Look::default()).is_none());
}
