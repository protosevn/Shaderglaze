//! The renderer's own draws: preparing the input, placing the result, and
//! looking for the edges of enlarged pixels.

use std::sync::Arc;

use anyhow::Result;
use ash::vk;
use bytemuck::{Pod, Zeroable};

use crate::chain::{Encoding, Light};
use crate::context::Context;
use crate::geometry::{DisplayOptions, Geometry, Rect, Size};
use crate::output::{HDR_FORMAT, OUTPUT_FORMAT};
use crate::resource::{Image, Sampler};

/// One triangle that covers the whole viewport.
const VERTEX: &str = "#version 450
void main() {
    vec2 corner = vec2((gl_VertexIndex << 1) & 2, gl_VertexIndex & 2);
    gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);
}
";

/// Picks the captured pixel at the centre of each emulated pixel.
const INPUT: &str = "#version 450
layout(set = 0, binding = 0) uniform sampler2D captured;
layout(push_constant) uniform Push {
    ivec4 content;
    vec4 grid;
    vec2 target;
    ivec2 flip;
    int turned;
} push;
layout(location = 0) out vec4 color;
void main() {
    vec2 uv = gl_FragCoord.xy / push.target;
    if (push.turned != 0) uv = vec2(uv.y, 1.0 - uv.x);
    uv = mix(uv, 1.0 - uv, vec2(push.flip));
    // With an even pixel size the centre falls exactly between two captured
    // pixels. The bias makes sure every row and column picks the same side.
    ivec2 at = ivec2(floor(mix(push.grid.xy, push.grid.zw, uv) - 0.01));
    at = push.content.xy + clamp(at, ivec2(0), push.content.zw - 1);
    color = vec4(texelFetch(captured, at, 0).rgb, 1.0);
}
";

const COMPOSITE: &str = "#version 450
layout(set = 0, binding = 0) uniform sampler2D picture;
layout(push_constant) uniform Push {
    vec2 origin;
    vec2 size;
    int turned;
    int change;
    float white;
} push;
layout(location = 0) out vec4 color;

const mat3 TO_BT2020 = mat3(
    0.6274, 0.0691, 0.0164,
    0.3293, 0.9195, 0.0880,
    0.0433, 0.0114, 0.8956);
const vec3 C = vec3(0.8359375, 18.8515625, 18.6875);
const vec2 M = vec2(0.1593017578125, 78.84375);

vec3 to_pq(vec3 srgb) {
    vec3 light = TO_BT2020 * pow(srgb, vec3(2.2)) * push.white / 10000.0;
    vec3 y = pow(light, vec3(M.x));
    return pow((C.x + C.y * y) / (1.0 + C.z * y), vec3(M.y));
}

vec3 from_pq(vec3 pq) {
    vec3 y = pow(pq, vec3(1.0 / M.y));
    vec3 light = pow(max(y - C.x, 0.0) / (C.y - C.z * y), vec3(1.0 / M.x));
    vec3 srgb = inverse(TO_BT2020) * light * 10000.0 / push.white;
    return pow(clamp(srgb, 0.0, 1.0), vec3(1.0 / 2.2));
}

void main() {
    vec2 uv = (gl_FragCoord.xy - push.origin) / push.size;
    if (push.turned != 0) uv = vec2(1.0 - uv.y, uv.x);
    vec3 value = textureLod(picture, uv, 0.0).rgb;
    if (push.change == 1) value = to_pq(clamp(value, 0.0, 1.0));
    if (push.change == 2) value = from_pq(clamp(value, 0.0, 1.0));
    color = vec4(value, 1.0);
}
";

/// Compares each column (above) and row (below) with the one before it, in as
/// many places as fit into a byte.
const CHANGES: &str = "#version 450
layout(set = 0, binding = 0) uniform sampler2D captured;
layout(push_constant) uniform Push {
    ivec4 content;
} push;
layout(location = 0) out vec4 count;
void main() {
    int at = int(gl_FragCoord.x);
    bool row = gl_FragCoord.y > 1.0;
    ivec2 size = row ? push.content.wz : push.content.zw;
    int changes = 0;
    if (at > 0 && at < size.x) {
        ivec2 back = row ? ivec2(0, 1) : ivec2(1, 0);
        for (int i = 0; i < 255; i++) {
            int along = (2 * i + 1) * size.y / 510;
            ivec2 here = push.content.xy + (row ? ivec2(along, at) : ivec2(at, along));
            vec3 change = texelFetch(captured, here, 0).rgb
                - texelFetch(captured, here - back, 0).rgb;
            changes += int(any(greaterThan(abs(change), vec3(1.5 / 255.0))));
        }
    }
    count = vec4(float(changes) / 255.0);
}
";

/// One byte per pixel, which every GPU can draw to.
pub(crate) const CHANGES_FORMAT: vk::Format = vk::Format::R8_UNORM;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct InputPush {
    content: [i32; 4],
    /// Left, top, right and bottom of the emulated pixels.
    grid: [f32; 4],
    target: [f32; 2],
    flip: [i32; 2],
    turned: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct CompositePush {
    origin: [f32; 2],
    size: [f32; 2],
    turned: i32,
    /// 1 to make it HDR, 2 to make it SDR.
    change: i32,
    white: f32,
}

/// How the picture that a shader made goes to the screen.
#[derive(Clone, Copy)]
pub(crate) struct Finish {
    pub rotated: bool,
    /// Smooth it, if it has another size.
    pub filter: bool,
    pub encoding: Encoding,
    pub light: Light,
}

pub(crate) struct Stages {
    input: Stage,
    composite: Stage,
    composite_hdr: Stage,
    changes: Stage,
    nearest: Sampler,
    linear: Sampler,
}

impl Stages {
    pub fn new(context: &Arc<Context>) -> Result<Self> {
        let composite = |format| Stage::new(context, COMPOSITE, format, size_of::<CompositePush>());
        let edge = vk::SamplerAddressMode::CLAMP_TO_EDGE;
        Ok(Self {
            input: Stage::new(
                context,
                INPUT,
                crate::chain::ORIGINAL_FORMAT,
                size_of::<InputPush>(),
            )?,
            composite: composite(OUTPUT_FORMAT)?,
            composite_hdr: composite(HDR_FORMAT)?,
            changes: Stage::new(context, CHANGES, CHANGES_FORMAT, size_of::<[i32; 4]>())?,
            nearest: Sampler::new(context, false, false, edge)?,
            linear: Sampler::new(context, true, false, edge)?,
        })
    }

    pub fn draw_input(
        &self,
        commands: vk::CommandBuffer,
        captured: &Image,
        original: &Image,
        geometry: &Geometry,
        options: &DisplayOptions,
    ) {
        let push = InputPush {
            content: corners(geometry.content),
            grid: [
                geometry.columns.start,
                geometry.rows.start,
                geometry.columns.end,
                geometry.rows.end,
            ],
            target: [original.size.width as f32, original.size.height as f32],
            flip: [
                i32::from(options.flip_horizontal),
                i32::from(options.flip_vertical),
            ],
            turned: i32::from(options.rotated),
        };
        let area = Rect {
            x: 0,
            y: 0,
            size: original.size,
        };
        self.input.draw(
            commands,
            captured,
            &self.nearest,
            original,
            area,
            bytemuck::bytes_of(&push),
        );
    }

    /// `target` is two pixels high, and as long as the longer side of the
    /// content.
    pub fn draw_changes(
        &self,
        commands: vk::CommandBuffer,
        captured: &Image,
        content: Rect,
        target: &Image,
    ) {
        let area = Rect {
            x: 0,
            y: 0,
            size: target.size,
        };
        self.changes.draw(
            commands,
            captured,
            &self.nearest,
            target,
            area,
            bytemuck::bytes_of(&corners(content)),
        );
    }

    pub fn draw_composite(
        &self,
        commands: vk::CommandBuffer,
        picture: &Image,
        output: &Image,
        geometry: &Geometry,
        finish: Finish,
    ) {
        let light = finish.light;
        let placement = geometry.placement;
        let push = CompositePush {
            origin: [placement.x as f32, placement.y as f32],
            size: [placement.size.width as f32, placement.size.height as f32],
            turned: i32::from(finish.rotated),
            change: match (finish.encoding, light.hdr) {
                (Encoding::Srgb, true) => 1,
                (Encoding::Pq, false) => 2,
                _ => 0,
            },
            white: light.white,
        };
        // Usually an exact copy, which nearest keeps exact.
        let sampler = if finish.filter && picture.size != geometry.chain_viewport {
            &self.linear
        } else {
            &self.nearest
        };
        let stage = if light.hdr {
            &self.composite_hdr
        } else {
            &self.composite
        };
        stage.draw(
            commands,
            picture,
            sampler,
            output,
            placement,
            bytemuck::bytes_of(&push),
        );
    }
}

/// A position and a size, for a shader.
fn corners(area: Rect) -> [i32; 4] {
    let Size { width, height } = area.size;
    [area.x, area.y, width as i32, height as i32]
}

/// A pipeline that reads one image and writes another.
struct Stage {
    set_layout: vk::DescriptorSetLayout,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    context: Arc<Context>,
}

impl Stage {
    fn new(
        context: &Arc<Context>,
        fragment: &str,
        format: vk::Format,
        push_size: usize,
    ) -> Result<Self> {
        let device = &context.device;
        let mut stage = Self {
            set_layout: vk::DescriptorSetLayout::null(),
            pool: vk::DescriptorPool::null(),
            set: vk::DescriptorSet::null(),
            layout: vk::PipelineLayout::null(),
            pipeline: vk::Pipeline::null(),
            context: context.clone(),
        };
        let bindings = [vk::DescriptorSetLayoutBinding::default()
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
        let sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: 1,
        }];
        let ranges = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::FRAGMENT,
            offset: 0,
            size: push_size as u32,
        }];
        // SAFETY: standard creation; `stage` cleans up on early return.
        unsafe {
            stage.set_layout = device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            stage.pool = device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&sizes),
                None,
            )?;
            let layouts = [stage.set_layout];
            stage.set = device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(stage.pool)
                    .set_layouts(&layouts),
            )?[0];
            stage.layout = device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&layouts)
                    .push_constant_ranges(&ranges),
                None,
            )?;
        }
        let vertex = glaze_shader::compile_glsl(glaze_shader::Stage::Vertex, VERTEX)?;
        let fragment = glaze_shader::compile_glsl(glaze_shader::Stage::Fragment, fragment)?;
        stage.pipeline = create_pipeline(
            context,
            &PipelineInfo {
                vertex: &vertex,
                fragment: &fragment,
                layout: stage.layout,
                format,
                quad: false,
            },
        )?;
        Ok(stage)
    }

    fn draw(
        &self,
        commands: vk::CommandBuffer,
        source: &Image,
        sampler: &Sampler,
        target: &Image,
        area: Rect,
        push: &[u8],
    ) {
        let device = &self.context.device;
        let image = [vk::DescriptorImageInfo {
            sampler: sampler.raw,
            image_view: source.target,
            image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        }];
        let write = vk::WriteDescriptorSet::default()
            .dst_set(self.set)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&image);
        target.discard(commands, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
        // SAFETY: only one frame is ever in flight, so the set is idle, and all
        // handles are alive until the frame's fence is waited for.
        unsafe {
            device.update_descriptor_sets(&[write], &[]);
            begin_rendering(&self.context, commands, target, area, true);
            device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            device.cmd_bind_descriptor_sets(
                commands,
                vk::PipelineBindPoint::GRAPHICS,
                self.layout,
                0,
                &[self.set],
                &[],
            );
            device.cmd_push_constants(
                commands,
                self.layout,
                vk::ShaderStageFlags::FRAGMENT,
                0,
                push,
            );
            device.cmd_draw(commands, 3, 1, 0, 0);
            device.cmd_end_rendering(commands);
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let device = &self.context.device;
        // SAFETY: the renderer waits for each frame, so nothing is in use.
        unsafe {
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_pipeline_layout(self.layout, None);
            device.destroy_descriptor_pool(self.pool, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

/// Starts drawing to `target`, with the viewport at `area`.
///
/// # Safety
/// `commands` must be recording outside of a render pass, and `target` must be
/// in the colour attachment layout.
pub(crate) unsafe fn begin_rendering(
    context: &Context,
    commands: vk::CommandBuffer,
    target: &Image,
    area: Rect,
    clear: bool,
) {
    let Size { width, height } = target.size;
    let whole = vk::Rect2D {
        offset: vk::Offset2D::default(),
        extent: vk::Extent2D { width, height },
    };
    let attachment = [vk::RenderingAttachmentInfo::default()
        .image_view(target.target)
        .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .load_op(if clear {
            vk::AttachmentLoadOp::CLEAR
        } else {
            vk::AttachmentLoadOp::DONT_CARE
        })
        .store_op(vk::AttachmentStoreOp::STORE)
        .clear_value(vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [0.0, 0.0, 0.0, 1.0],
            },
        })];
    let info = vk::RenderingInfo::default()
        .render_area(whole)
        .layer_count(1)
        .color_attachments(&attachment);
    let viewport = vk::Viewport {
        x: area.x as f32,
        y: area.y as f32,
        width: area.size.width as f32,
        height: area.size.height as f32,
        min_depth: 0.0,
        max_depth: 1.0,
    };
    // The area may stick out of the target; only the visible part is drawn.
    let clip = |start: i32, length: u32, max: u32| {
        let from = start.clamp(0, max as i32);
        let to = start.saturating_add(length as i32).clamp(from, max as i32);
        (from, (to - from) as u32)
    };
    let (x, clip_width) = clip(area.x, area.size.width, width);
    let (y, clip_height) = clip(area.y, area.size.height, height);
    let scissor = vk::Rect2D {
        offset: vk::Offset2D { x, y },
        extent: vk::Extent2D {
            width: clip_width,
            height: clip_height,
        },
    };
    // SAFETY: guaranteed by the caller.
    unsafe {
        context.device.cmd_begin_rendering(commands, &info);
        context.device.cmd_set_viewport(commands, 0, &[viewport]);
        context.device.cmd_set_scissor(commands, 0, &[scissor]);
    }
}

pub(crate) struct PipelineInfo<'a> {
    pub vertex: &'a [u32],
    pub fragment: &'a [u32],
    pub layout: vk::PipelineLayout,
    pub format: vk::Format,
    /// Whether vertices come from the slang quad or from the vertex index.
    pub quad: bool,
}

/// Bytes per vertex of the slang quad: a vec4 position and a vec2 coordinate.
pub(crate) const QUAD_STRIDE: u32 = 24;

pub(crate) fn create_pipeline(context: &Context, info: &PipelineInfo<'_>) -> Result<vk::Pipeline> {
    let device = &context.device;
    let module = |code: &[u32]| {
        let info = vk::ShaderModuleCreateInfo::default().code(code);
        // SAFETY: the code came from shaderc, and cached copies are checksummed.
        unsafe { device.create_shader_module(&info, None) }
    };
    let vertex = module(info.vertex)?;
    let fragment = match module(info.fragment) {
        Ok(module) => module,
        Err(error) => {
            // SAFETY: the module is unused.
            unsafe { device.destroy_shader_module(vertex, None) };
            return Err(error.into());
        }
    };

    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vertex)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fragment)
            .name(c"main"),
    ];
    let bindings = [vk::VertexInputBindingDescription {
        binding: 0,
        stride: QUAD_STRIDE,
        input_rate: vk::VertexInputRate::VERTEX,
    }];
    let attributes = [
        vk::VertexInputAttributeDescription {
            location: 0,
            binding: 0,
            format: vk::Format::R32G32B32A32_SFLOAT,
            offset: 0,
        },
        vk::VertexInputAttributeDescription {
            location: 1,
            binding: 0,
            format: vk::Format::R32G32_SFLOAT,
            offset: 16,
        },
    ];
    let mut vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
    if info.quad {
        vertex_input = vertex_input
            .vertex_binding_descriptions(&bindings)
            .vertex_attribute_descriptions(&attributes);
    }
    let assembly = vk::PipelineInputAssemblyStateCreateInfo::default().topology(if info.quad {
        vk::PrimitiveTopology::TRIANGLE_STRIP
    } else {
        vk::PrimitiveTopology::TRIANGLE_LIST
    });
    let viewport = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let raster = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.0);
    let samples = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let blends = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blends);
    let dynamic = vk::PipelineDynamicStateCreateInfo::default()
        .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
    let formats = [info.format];
    let mut rendering =
        vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);
    let create = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vertex_input)
        .input_assembly_state(&assembly)
        .viewport_state(&viewport)
        .rasterization_state(&raster)
        .multisample_state(&samples)
        .color_blend_state(&blend)
        .dynamic_state(&dynamic)
        .layout(info.layout)
        .push_next(&mut rendering);
    // SAFETY: everything `create` points at lives until the end of this
    // function, and modules may be destroyed once the pipeline exists.
    unsafe {
        let result = device.create_graphics_pipelines(vk::PipelineCache::null(), &[create], None);
        device.destroy_shader_module(vertex, None);
        device.destroy_shader_module(fragment, None);
        Ok(result.map_err(|(_, error)| error)?[0])
    }
}
