//! A live brush stroke painted on the GPU, for very large round brushes.
//!
//! While the CPU renders the stroke that commits (`photocraft_paint::StrokeRenderer`, on the canvas's
//! paint thread), the canvas refreshes the document as it was before the stroke, and the compositor
//! draws the painted layer from textures of its own: for each page cell the stroke reaches, a copy of
//! the pre-stroke page, the stroke's coverage buffer and the page with the coverage composited on it
//! (`stroke.wgsl`). A dab updates only those, so no layer tile is uploaded while the stroke runs; the
//! commit uploads the CPU's pixels once.
//!
//! The coverage model is the CPU stroke buffer's (see [`photocraft_paint::RoundDab`]): flow builds
//! up to each dab's opacity ceiling, and the buffer composites onto the pre-stroke pixels at the
//! stroke opacity. 8-bit pages are not dithered, and a 16- or 32-bit page holds half floats, so the
//! preview matches the commit within those roundings.

use std::collections::HashMap;

use photocraft_doc::{DocId, Document, LayerId};
use photocraft_geom::Rect;
use photocraft_paint::{RoundDab, StrokeStyle};

use super::batch::tile_grid;
use super::paging::cell_rect;
use super::textures::{Cell, Stats, Tex, TexKind};
use super::{Compositor, Role, Unsupported};

const SHADER: &str = include_str!("stroke.wgsl");

/// Most GPU memory a live stroke's textures and buffers may take (each page cell it reaches costs
/// two page textures and a coverage buffer: 80 MiB for a 16- or 32-bit 2048² cell).
pub const STROKE_BUDGET: u64 = 1 << 30;

/// Uniform records are this far apart (WebGPU's largest `minUniformBufferOffsetAlignment`).
const RECORD: u64 = 256;

/// The stroke's pipelines, built on its first dab.
pub(crate) struct StrokeKit {
    dab_bgl: wgpu::BindGroupLayout,
    dab: wgpu::ComputePipeline,
    comp_bgl: HashMap<wgpu::TextureFormat, (wgpu::BindGroupLayout, wgpu::ComputePipeline)>,
}

/// One page cell the stroke reaches.
pub(crate) struct StrokeCell {
    /// Document pixels the textures cover: the cell inside the canvas's tile grid.
    pub(crate) region: Rect,
    pre: Tex,
    /// What the compositor samples for the layer in this cell.
    pub(crate) out: Tex,
    cov: wgpu::Buffer,
}

/// The live stroke ([`Compositor::stroke_begin`]).
pub(crate) struct GpuStroke {
    pub(crate) doc: DocId,
    pub(crate) layer: LayerId,
    style: StrokeStyle,
    pub(crate) cells: HashMap<Cell, StrokeCell>,
    bytes: u64,
}

impl StrokeKit {
    fn new(device: &wgpu::Device) -> Result<Self, Unsupported> {
        let (dab_src, _) = SHADER.split_once("//!composite").ok_or_else(|| Unsupported("stroke shader".into()))?;
        let module =
            device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("pc_stroke_dab"), source: wgpu::ShaderSource::Wgsl(dab_src.into()) });
        let dab_bgl =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label: Some("pc_stroke_dab"), entries: &[uniform(0), storage(1, false)] });
        let dab = pipeline(device, "pc_stroke_dab", &dab_bgl, &module, "cs_dab");
        Ok(Self { dab_bgl, dab, comp_bgl: HashMap::new() })
    }

    fn composite(&mut self, device: &wgpu::Device, format: wgpu::TextureFormat) -> Result<&(wgpu::BindGroupLayout, wgpu::ComputePipeline), Unsupported> {
        let name = match format {
            wgpu::TextureFormat::Rgba8Unorm => "rgba8unorm",
            wgpu::TextureFormat::Rgba16Float => "rgba16float",
            other => return Err(Unsupported(format!("live GPU stroke on a {other:?} page"))),
        };
        if let std::collections::hash_map::Entry::Vacant(slot) = self.comp_bgl.entry(format) {
            let (_, comp_src) = SHADER.split_once("//!composite").ok_or_else(|| Unsupported("stroke shader".into()))?;
            let src = comp_src.replace("{{FORMAT}}", name);
            let module =
                device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("pc_stroke_composite"), source: wgpu::ShaderSource::Wgsl(src.into()) });
            let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("pc_stroke_composite"),
                entries: &[
                    uniform(0),
                    storage(1, true),
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: false },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::StorageTexture {
                            access: wgpu::StorageTextureAccess::WriteOnly,
                            format,
                            view_dimension: wgpu::TextureViewDimension::D2,
                        },
                        count: None,
                    },
                ],
            });
            let pipe = pipeline(device, "pc_stroke_composite", &bgl, &module, "cs_composite");
            slot.insert((bgl, pipe));
        }
        self.comp_bgl.get(&format).ok_or_else(|| Unsupported("stroke pipeline".into()))
    }
}

fn uniform(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: true, min_binding_size: None },
        count: None,
    }
}

fn storage(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Storage { read_only }, has_dynamic_offset: false, min_binding_size: None },
        count: None,
    }
}

fn pipeline(device: &wgpu::Device, label: &str, bgl: &wgpu::BindGroupLayout, module: &wgpu::ShaderModule, entry: &str) -> wgpu::ComputePipeline {
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some(label), bind_group_layouts: &[Some(bgl)], immediate_size: 0 });
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        layout: Some(&layout),
        module,
        entry_point: Some(entry),
        compilation_options: Default::default(),
        cache: None,
    })
}

/// `values` as little-endian bytes.
fn words(ints: [i32; 8], floats: &[f32]) -> Vec<u8> {
    let mut out: Vec<u8> = ints.iter().flat_map(|v| v.to_le_bytes()).collect();
    out.extend(floats.iter().flat_map(|v| v.to_le_bytes()));
    out.resize(RECORD as usize, 0);
    out
}

/// Workgroups covering `r` (16 × 16 each).
fn groups(r: Rect) -> (u32, u32) {
    (r.width().div_ceil(16), r.height().div_ceil(16))
}

impl Compositor {
    /// Start a live stroke on `layer` of document `doc`, composited with `style`. Until
    /// [`Compositor::stroke_end`], renders of that document draw the layer's content from the
    /// stroke's textures where it has painted ([`Compositor::stroke_dabs`]) and its pre-stroke
    /// pages elsewhere; render the document as it was before the stroke.
    pub fn stroke_begin(&mut self, doc: DocId, layer: LayerId, style: StrokeStyle) {
        self.stroke = Some(GpuStroke { doc, layer, style, cells: HashMap::new(), bytes: 0 });
    }

    /// End the live stroke and free its textures.
    pub fn stroke_end(&mut self) {
        self.stroke = None;
    }

    /// The layer a live stroke paints in document `doc`.
    pub fn stroke_layer(&self, doc: DocId) -> Option<LayerId> {
        self.stroke.as_ref().filter(|s| s.doc == doc).map(|s| s.layer)
    }

    /// GPU memory the live stroke holds.
    pub fn stroke_bytes(&self) -> u64 {
        self.stroke.as_ref().map_or(0, |s| s.bytes)
    }

    /// Paint `dabs` into the live stroke on `doc` (the document before the stroke) and submit the
    /// work. Returns the canvas pixels that changed, for the caller to refresh. An `Err` leaves
    /// what was painted before it; the caller then ends the stroke and shows the CPU's.
    pub fn stroke_dabs(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, doc: &Document, dabs: &[RoundDab]) -> Result<Rect, Unsupported> {
        let Some(stroke) = self.stroke.as_ref() else { return Err(Unsupported("no live GPU stroke".into())) };
        if stroke.doc != doc.id {
            return Err(Unsupported("the live GPU stroke belongs to another document".into()));
        }
        let layer = stroke.layer;
        let canvas = doc.bounds();
        let grid = tile_grid(canvas);
        let page = self.page as i32;
        let parts: Vec<(Rect, Vec<Cell>)> = dabs
            .iter()
            .map(|d| {
                let r = d.rect.intersect(&canvas);
                let cells = if r.is_empty() {
                    Vec::new()
                } else {
                    (r.y0.div_euclid(page)..=(r.y1 - 1).div_euclid(page))
                        .flat_map(|cy| (r.x0.div_euclid(page)..=(r.x1 - 1).div_euclid(page)).map(move |cx| (cx, cy)))
                        .collect()
                };
                (r, cells)
            })
            .collect();
        let damage = parts.iter().fold(Rect::EMPTY, |a, (r, _)| a.union(r));
        if damage.is_empty() {
            return Ok(damage);
        }
        if let Some(f) = self.fault() {
            return Err(Unsupported(f.to_string()));
        }
        let surface = doc.layer(layer).and_then(|l| l.surface()).ok_or_else(|| Unsupported("the live stroke's layer has no pixels".into()))?;
        let kind = TexKind::for_surface(Role::Content, surface.format());
        let format = kind.format();
        if !matches!(kind, TexKind::Rgba8Direct | TexKind::Rgba8 | TexKind::Rgba16F) || surface.default_pixel().iter().any(|v| *v != 0.0) {
            return Err(Unsupported("live GPU stroke on this layer".into()));
        }
        if self.stroke_kit.is_none() {
            self.stroke_kit = Some(StrokeKit::new(device)?);
        }
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("pc_stroke") });
        let mut stats = Stats::default();
        // A failed allocation of the last render is that render's (see `sync`).
        self.layer_alloc = None;
        // Cells the dabs reach for the first time: the pre-stroke page, brought up to date and copied.
        let mut new_cells: Vec<Cell> = parts.iter().flat_map(|(_, c)| c.iter().copied()).collect();
        new_cells.sort_unstable();
        new_cells.dedup();
        new_cells.retain(|c| self.stroke.as_ref().is_some_and(|s| !s.cells.contains_key(c)));
        for cell in new_cells {
            let region = cell_rect(cell, self.page).intersect(&grid);
            let (w, h) = (region.width(), region.height());
            let bytes = u64::from(w) * u64::from(h) * (2 * kind.bytes_per_pixel() as u64 + 4);
            if self.stroke.as_ref().is_some_and(|s| s.bytes + bytes > STROKE_BUDGET) {
                return Err(Unsupported("the live GPU stroke reached its memory budget".into()));
            }
            let usage = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
            let pre = Tex::new(device, "pc_stroke_pre", w, h, format, usage);
            let out = Tex::new(device, "pc_stroke_out", w, h, format, usage | wgpu::TextureUsages::STORAGE_BINDING);
            let cov = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("pc_stroke_cov"),
                size: u64::from(w) * u64::from(h) * 4,
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            });
            // The layer's pages in this cell as they are now (unchanged tiles upload nothing).
            let area = surface.tile_bounds().intersect(&grid).intersect(&cell_rect(cell, self.page));
            if let Some((key, _)) = self.sync(device, queue, &mut encoder, doc.id, (layer, Role::Content, cell), surface, area, &mut stats)
                && let Some(r) = self.residents.get(&key)
            {
                let at = r.region;
                for t in [&pre, &out] {
                    encoder.copy_texture_to_texture(
                        r.texture.as_image_copy(),
                        wgpu::TexelCopyTextureInfo {
                            texture: &t.texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d { x: (at.x0 - region.x0) as u32, y: (at.y0 - region.y0) as u32, z: 0 },
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::Extent3d { width: at.width(), height: at.height(), depth_or_array_layers: 1 },
                    );
                }
            } else if !area.is_empty() {
                return Err(Unsupported(self.layer_alloc.clone().unwrap_or_else(|| "the layer's page couldn't be made resident".into())));
            }
            if let Some(s) = self.stroke.as_mut() {
                s.bytes += bytes;
                s.cells.insert(cell, StrokeCell { region, pre, out, cov });
            }
        }
        let Some(kit) = self.stroke_kit.as_mut() else { return Err(Unsupported("stroke pipelines".into())) };
        let Some(stroke) = self.stroke.as_ref() else { return Err(Unsupported("no live GPU stroke".into())) };
        // One record per (dab, cell) dispatch, then one per cell composite.
        let mut records: Vec<u8> = Vec::new();
        let mut dispatches: Vec<(Cell, Rect)> = Vec::new();
        for (d, (r, cells)) in dabs.iter().zip(&parts) {
            for cell in cells {
                let Some(c) = stroke.cells.get(cell) else { continue };
                let rr = r.intersect(&c.region);
                if rr.is_empty() {
                    continue;
                }
                let o = c.region;
                records.extend(words(
                    [rr.x0, rr.y0, rr.x1, rr.y1, o.x0, o.y0, o.width() as i32, 0],
                    &[
                        d.center[0],
                        d.center[1],
                        d.alpha,
                        d.ceiling,
                        d.rotation[0],
                        d.rotation[1],
                        d.rotation[2],
                        d.rotation[3],
                        d.roundness,
                        d.core,
                        d.shoulder,
                        d.reach2,
                        if d.small { 1.0 } else { 0.0 },
                        d.small_reach2,
                    ],
                ));
                dispatches.push((*cell, rr));
            }
        }
        let mut touched: Vec<(Cell, Rect)> = Vec::new();
        for (cell, rr) in &dispatches {
            match touched.iter_mut().find(|(c, _)| c == cell) {
                Some((_, r)) => *r = r.union(rr),
                None => touched.push((*cell, *rr)),
            }
        }
        let s = &stroke.style;
        let first_composite = records.len() as u64;
        for (cell, rr) in &touched {
            let Some(c) = stroke.cells.get(cell) else { continue };
            let o = c.region;
            records.extend(words(
                [rr.x0, rr.y0, rr.x1, rr.y1, o.x0, o.y0, o.width() as i32, 0],
                &[s.color[0], s.color[1], s.color[2], s.color[3], s.opacity, if s.erase { 1.0 } else { 0.0 }, 0.0, 0.0],
            ));
        }
        let ubuf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("pc_stroke_records"),
            size: records.len() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&ubuf, 0, &records);
        let record = wgpu::BufferBinding { buffer: &ubuf, offset: 0, size: std::num::NonZeroU64::new(RECORD) };
        let dab_groups: HashMap<Cell, wgpu::BindGroup> = touched
            .iter()
            .filter_map(|(cell, _)| {
                let c = stroke.cells.get(cell)?;
                let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("pc_stroke_dab"),
                    layout: &kit.dab_bgl,
                    entries: &[
                        wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::Buffer(record.clone()) },
                        wgpu::BindGroupEntry { binding: 1, resource: c.cov.as_entire_binding() },
                    ],
                });
                Some((*cell, bg))
            })
            .collect();
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("pc_stroke_dabs"), timestamp_writes: None });
            pass.set_pipeline(&kit.dab);
            for (i, (cell, rr)) in dispatches.iter().enumerate() {
                let Some(bg) = dab_groups.get(cell) else { continue };
                pass.set_bind_group(0, bg, &[(i as u64 * RECORD) as u32]);
                let (gx, gy) = groups(*rr);
                pass.dispatch_workgroups(gx, gy, 1);
            }
        }
        let (bgl, pipe) = kit.composite(device, format)?;
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("pc_stroke_composite"), timestamp_writes: None });
            pass.set_pipeline(pipe);
            for (i, (cell, rr)) in touched.iter().enumerate() {
                let Some(c) = stroke.cells.get(cell) else { continue };
                let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("pc_stroke_composite"),
                    layout: bgl,
                    entries: &[
                        wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::Buffer(record.clone()) },
                        wgpu::BindGroupEntry { binding: 1, resource: c.cov.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&c.pre.view) },
                        wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&c.out.view) },
                    ],
                });
                pass.set_bind_group(0, &bg, &[(first_composite + i as u64 * RECORD) as u32]);
                let (gx, gy) = groups(*rr);
                pass.dispatch_workgroups(gx, gy, 1);
            }
        }
        queue.submit([encoder.finish()]);
        Ok(damage)
    }

    /// The live stroke's texture for `layer`'s content in `cell` of document `doc`, and its region.
    pub(crate) fn stroke_page(&self, doc: DocId, layer: LayerId, role: Role, cell: Cell) -> Option<&StrokeCell> {
        let s = self.stroke.as_ref().filter(|s| s.doc == doc && s.layer == layer && role == Role::Content)?;
        s.cells.get(&cell)
    }
}
