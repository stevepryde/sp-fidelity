//! Complete FSR 3.1 host sequences through wgpu, replayed pass by pass with
//! AMD's unchanged HLSL from the captured inputs. Every UAV mip is compared.
//! The strict accumulator, luma history and padded depth controls use corrected HLSL.
//!
//! Run explicitly after generating the selected variants:
//! `cargo test -p sp-fidelity-oracle --release --test fsr3upscaler_passes -- --ignored --nocapture`
#[path = "support/fsr3upscaler_gpu.rs"]
mod gpu_support;
#[path = "support/fsr3upscaler.rs"]
mod support;
use serde_json::{Value, json};
use sp_fidelity::blob_accessors::ffx_get_permutation_blob_by_index;
use sp_fidelity::fsr3upscaler::*;
use sp_fidelity::interface::FfxInterface;
use sp_fidelity::shaders::ffx_get_wgsl_source;
use sp_fidelity::types::*;
use sp_fidelity_oracle::gpu::{self, Capture, Input};
use sp_fidelity_oracle::{FSR3UPSCALER, compare, pass};
use sp_fidelity_wgpu::{FfxWgpuResourceSet, ffx_get_interface_wgpu};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use support::{Case, Op, RenderSize};

/// An application texture. One the effect writes is allocated as the
/// backend's passes declare it: on the core resource set (`core`) a narrow
/// format is its RGBA one and the previous depth takes no atomics.
fn texture(
    device: &wgpu::Device,
    size: (u32, u32),
    format: wgpu::TextureFormat,
    writable: bool,
    set: FfxWgpuResourceSet,
) -> wgpu::Texture {
    let core = set == FfxWgpuResourceSet::Core;
    let format = match format {
        wgpu::TextureFormat::Rg16Float if writable && core => wgpu::TextureFormat::Rgba16Float,
        wgpu::TextureFormat::R8Unorm if writable && core => wgpu::TextureFormat::Rgba8Unorm,
        format => format,
    };
    device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: size.0,
            height: size.1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST
            | if writable {
                wgpu::TextureUsages::STORAGE_BINDING
                    | if format == wgpu::TextureFormat::R32Uint && set == FfxWgpuResourceSet::Sdk {
                        wgpu::TextureUsages::STORAGE_ATOMIC
                    } else {
                        wgpu::TextureUsages::empty()
                    }
            } else {
                wgpu::TextureUsages::empty()
            },
        view_formats: &[],
    })
}

fn half(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exponent = ((bits >> 23) & 0xff) as i32 - 112;
    if exponent <= 0 {
        return sign;
    }
    sign | (((exponent as u32) << 10 | (bits & 0x7f_ffff) >> 13) + ((bits >> 12) & 1)).min(0x7c00)
        as u16
}

fn image(size: (u32, u32), mut texel: impl FnMut(u32, u32) -> Vec<u8>) -> Vec<u8> {
    let mut bytes = Vec::new();
    for y in 0..size.1 {
        for x in 0..size.0 {
            bytes.extend(texel(x, y));
        }
    }
    bytes
}

fn color(size: (u32, u32), frame: usize, opaque: bool) -> Vec<u8> {
    image(size, |x, y| {
        let stripe = if (x + frame as u32 * 3) % 19 < 7 {
            2.0
        } else {
            0.5
        };
        let alpha = if !opaque && (x + y) % 11 < 3 {
            0.25
        } else {
            1.0
        };
        let rgb = [
            0.125 + (x % 31) as f32 / 32.0,
            0.25 + (y % 23) as f32 / 32.0,
            stripe,
        ];
        [rgb[0] * alpha, rgb[1] * alpha, rgb[2] * alpha, 1.0]
            .into_iter()
            .flat_map(|v| half(v).to_le_bytes())
            .collect()
    })
}

struct Application {
    inputs: Vec<Input>,
}
impl Application {
    fn new(gpu: &gpu::Gpu, render: (u32, u32), display: (u32, u32), display_mv: bool) -> Self {
        let mv_size = if display_mv { display } else { render };
        let resources = [
            (
                "dilated-depth",
                render,
                FfxSurfaceFormat::R32Float,
                wgpu::TextureFormat::R32Float,
                vec![0; (render.0 * render.1 * 4) as usize],
                true,
            ),
            (
                "dilated-motion-vectors",
                render,
                FfxSurfaceFormat::R16G16Float,
                wgpu::TextureFormat::Rg16Float,
                vec![0; (render.0 * render.1 * 4) as usize],
                true,
            ),
            (
                "reconstructed-prev-nearest-depth",
                render,
                FfxSurfaceFormat::R32Uint,
                wgpu::TextureFormat::R32Uint,
                vec![0; (render.0 * render.1 * 4) as usize],
                true,
            ),
            (
                "color",
                render,
                FfxSurfaceFormat::R16G16B16A16Float,
                wgpu::TextureFormat::Rgba16Float,
                color(render, 0, false),
                false,
            ),
            (
                "opaque-only",
                render,
                FfxSurfaceFormat::R16G16B16A16Float,
                wgpu::TextureFormat::Rgba16Float,
                color(render, 0, true),
                false,
            ),
            (
                "depth",
                render,
                FfxSurfaceFormat::R32Float,
                wgpu::TextureFormat::R32Float,
                image(render, |x, y| {
                    (0.1 + (x + y) as f32 / (render.0 + render.1) as f32 * 0.8)
                        .to_le_bytes()
                        .to_vec()
                }),
                false,
            ),
            (
                "motion-vectors",
                mv_size,
                FfxSurfaceFormat::R16G16Float,
                wgpu::TextureFormat::Rg16Float,
                image(mv_size, |x, y| {
                    [
                        half((x % 5) as f32 / 4096.0),
                        half(-((y % 3) as f32) / 4096.0),
                    ]
                    .into_iter()
                    .flat_map(u16::to_le_bytes)
                    .collect()
                }),
                false,
            ),
            (
                "exposure",
                (1, 1),
                FfxSurfaceFormat::R32Float,
                wgpu::TextureFormat::R32Float,
                1f32.to_le_bytes().to_vec(),
                false,
            ),
            (
                "reactive",
                render,
                FfxSurfaceFormat::R8Unorm,
                wgpu::TextureFormat::R8Unorm,
                image(render, |x, y| vec![if (x + y) % 17 < 4 { 192 } else { 0 }]),
                false,
            ),
            (
                "transparency-and-composition",
                render,
                FfxSurfaceFormat::R8Unorm,
                wgpu::TextureFormat::R8Unorm,
                image(render, |x, y| {
                    vec![if (x * 3 + y) % 13 < 2 { 96 } else { 0 }]
                }),
                false,
            ),
            (
                "output",
                display,
                FfxSurfaceFormat::R16G16B16A16Float,
                wgpu::TextureFormat::Rgba16Float,
                vec![0; (display.0 * display.1 * 8) as usize],
                true,
            ),
            (
                "out-reactive",
                render,
                FfxSurfaceFormat::R8Unorm,
                wgpu::TextureFormat::R8Unorm,
                vec![0; (render.0 * render.1) as usize],
                true,
            ),
        ];
        Self {
            inputs: resources
                .into_iter()
                .map(|(name, size, format, native_format, bytes, writable)| {
                    let texture = texture(
                        &gpu.device,
                        size,
                        native_format,
                        writable,
                        gpu.resource_set(),
                    );
                    gpu::upload(
                        &gpu.queue,
                        &texture,
                        &sp_fidelity_wgpu::ffx_texels_from_sdk_wgpu(
                            format,
                            texture.format(),
                            &bytes,
                        ),
                    );
                    Input {
                        name,
                        texture,
                        format,
                        cube: false,
                        bytes,
                    }
                })
                .collect(),
        }
    }
    fn input(&self, name: &str) -> &Input {
        self.inputs.iter().find(|i| i.name == name).unwrap()
    }
}

fn write_cpp_trace(
    directory: &Path,
    name: &str,
    capabilities: FfxDeviceCapabilities,
    case: &Case,
    application: &Application,
) -> Vec<Value> {
    let (events, init_data) = support::run_cpp(name, capabilities, &case.words());
    // Application UAVs need writable allocations in the Metal oracle.
    let mut trace = String::new();
    for name in [
        "output",
        "out-reactive",
        "dilated-depth",
        "dilated-motion-vectors",
        "reconstructed-prev-nearest-depth",
    ] {
        let input = application.input(name);
        let t = &input.texture;
        trace += &json!([
            "resource",
            name,
            FfxResourceType::Texture2D as u32,
            input.format as u32,
            t.width(),
            t.height(),
            1,
            FFX_RESOURCE_USAGE_UAV,
            FfxResourceInitDataType::Uninitialized as u32,
            0,
            0
        ])
        .to_string();
        trace.push('\n');
    }
    for event in &events {
        trace += &event.to_string();
        trace.push('\n');
    }
    fs::write(directory.join("cpp.jsonl"), trace).unwrap();
    for (name, bytes) in init_data {
        fs::write(directory.join("inputs").join(format!("{name}.bin")), bytes).unwrap();
    }
    events
}

/// SDK-P39 negative control. AMD's C++ host and unchanged HLSL carry their
/// own history from synthetic application inputs. No captured port data.
/// At the hit both halves receive exactly the same warm row over gray.
/// Only the left half had one extra FP16 ULP of green in its history.
#[test]
#[ignore = "needs Metal, clang++ and compiled FSR 3.1 shader variants"]
fn original_hlsl_pulls_a_warm_strip_into_dark_history() {
    let name = "fsr3upscaler-warm-strip";
    let directory = gpu::case_directory(name);
    let gpu = gpu::Gpu::new(false, None);
    let render = (32, 24);
    let display = (48, 36);
    let mut application = Application::new(&gpu, render, display, false);
    for input in &mut application.inputs {
        match input.name {
            "depth" => input.bytes = (0.3f32 / 200.0).to_le_bytes().repeat(32 * 24),
            "motion-vectors" | "reactive" | "transparency-and-composition" => input.bytes.fill(0),
            _ => {}
        }
    }
    let mut ops = Vec::new();
    let mut updates = Vec::new();
    for frame in 0..=12 {
        let mut f = support::frame(0, RenderSize::Explicit(render.0, render.1));
        f.present |= support::EXPOSURE | support::SHARED;
        f.motion_vector_scale = (-32.0, -24.0);
        f.camera_near = f32::MAX;
        f.camera_far = 0.3;
        f.reset = frame == 0;
        // Centre render row 12 on output row 18 on the hit.
        f.jitter = if frame == 12 {
            support::Jitter::Explicit(0.0, 12.5 - 18.5 * 24.0 / 36.0)
        } else {
            support::Jitter::Sequence(frame)
        };
        ops.push(Op::Dispatch(f));
        let color = image(render, |x, y| {
            let gray = 1.0 / 32.0;
            let rgba = if frame == 12 && y == 12 {
                [4.0, 3.0, 2.0, 1.0]
            } else if frame < 12 && x < 16 {
                [gray, gray + 1.0 / 32768.0, gray, 1.0]
            } else {
                [gray, gray, gray, 1.0]
            };
            rgba.into_iter()
                .flat_map(|v| half(v).to_le_bytes())
                .collect()
        });
        updates.push(vec![("color", color)]);
    }
    let case = Case {
        flags: FFX_FSR3UPSCALER_ENABLE_HIGH_DYNAMIC_RANGE
            | FFX_FSR3UPSCALER_ENABLE_DEPTH_INVERTED
            | FFX_FSR3UPSCALER_ENABLE_DEPTH_INFINITE,
        max_render: render,
        display,
        color: render,
        ops,
    };
    gpu::write_inputs(&directory, &application.inputs, &updates);
    write_cpp_trace(
        &directory,
        name,
        support::wave32_fp32(),
        &case,
        &application,
    );
    let output = directory.join("original");
    gpu::run_strict_sequence(&directory, &FSR3UPSCALER.shaders(), &output);
    let red = |frame, x: usize| {
        let path = format!("frame-{frame}/fsr3upscaler_accumulate/output.mip-0.bin");
        let data = fs::read(output.join(path)).unwrap();
        let offset = (18 * 48 + x) * 8;
        compare::half(u16::from_le_bytes([data[offset], data[offset + 1]]))
    };
    // Same display subpixel phase, away from the seam and image borders.
    let before = [red(11, 12), red(11, 36)];
    let hit = [red(12, 12), red(12, 36)];
    eprintln!("AMD original: settled {before:?}, warm strip {hit:?}");
    assert!(before.iter().all(|v| (v - 1.0 / 32.0).abs() < 0.001));
    assert!(hit[0] > 0.25 && hit[1] < 0.25, "SDK-P39 control: {hit:?}");
}

fn dispatch_case(
    gpu: &gpu::Gpu,
    directory: &Path,
    name: &str,
    lut: bool,
    application: &Application,
    case: &Case,
    updates: &[Vec<(&str, Vec<u8>)>],
) -> Vec<Value> {
    let render = case.max_render;
    let display = case.display;
    let flags = case.flags;
    let (backend, interface) = ffx_get_interface_wgpu(&gpu.device);
    let mut capabilities = backend.borrow_mut().get_device_capabilities().unwrap();
    if lut {
        capabilities.wave_lane_count_min = 32;
        capabilities.wave_lane_count_max = 64;
        capabilities.maximum_supported_shader_model = FfxShaderModel::ShaderModel6_2;
    }
    let interface = gpu_support::with_capabilities(interface, capabilities);
    gpu::write_inputs(directory, &application.inputs, updates);
    let events = write_cpp_trace(directory, name, capabilities, case, application);
    let mut context = FfxFsr3UpscalerContext::default();
    ffx_fsr3_upscaler_context_create(
        &mut context,
        &FfxFsr3UpscalerContextDescription {
            flags,
            max_render_size: FfxDimensions2D {
                width: render.0,
                height: render.1,
            },
            max_upscale_size: FfxDimensions2D {
                width: display.0,
                height: display.1,
            },
            fp_message: None,
            backend_interface: interface,
        },
    )
    .unwrap();
    let capture = Capture::install(&mut backend.borrow_mut(), directory, &FSR3UPSCALER);
    for (index, op) in case.ops.iter().enumerate() {
        for (name, bytes) in &updates[index] {
            gpu::upload(&gpu.queue, &application.input(name).texture, bytes);
        }
        capture.set_frame(index);
        let command_list = backend
            .borrow_mut()
            .ffx_get_command_list_wgpu(gpu.device.create_command_encoder(&Default::default()));
        // The SDK's description of each, which a core-set allocation's own
        // format differs from.
        let resource = |name: &str, write| {
            let input = application.input(name);
            backend.borrow_mut().ffx_get_described_resource_wgpu(
                &input.texture,
                FfxResourceDescription {
                    format: input.format,
                    ..sp_fidelity_wgpu::ffx_get_resource_description_wgpu(&input.texture)
                },
                name,
                if write {
                    FFX_RESOURCE_STATE_UNORDERED_ACCESS
                } else {
                    FFX_RESOURCE_STATE_COMPUTE_READ
                },
            )
        };
        match op {
            Op::Dispatch(f) => {
                let RenderSize::Explicit(width, height) = f.render else {
                    unreachable!()
                };
                let phase =
                    ffx_fsr3_upscaler_get_jitter_phase_count(width as i32, display.0 as i32);
                let support::Jitter::Sequence(jitter_index) = f.jitter else {
                    unreachable!()
                };
                let (x, y) = ffx_fsr3_upscaler_get_jitter_offset(jitter_index, phase).unwrap();
                ffx_fsr3_upscaler_context_dispatch(
                    &mut context,
                    &FfxFsr3UpscalerDispatchDescription {
                        command_list,
                        color: resource("color", false),
                        depth: resource("depth", false),
                        motion_vectors: resource("motion-vectors", false),
                        exposure: resource("exposure", false),
                        reactive: if f.present & support::REACTIVE != 0 {
                            resource("reactive", false)
                        } else {
                            Default::default()
                        },
                        transparency_and_composition: if f.present
                            & support::TRANSPARENCY_AND_COMPOSITION
                            != 0
                        {
                            resource("transparency-and-composition", false)
                        } else {
                            Default::default()
                        },
                        output: resource("output", true),
                        dilated_depth: resource("dilated-depth", true),
                        dilated_motion_vectors: resource("dilated-motion-vectors", true),
                        reconstructed_prev_nearest_depth: resource(
                            "reconstructed-prev-nearest-depth",
                            true,
                        ),
                        jitter_offset: FfxFloatCoords2D { x, y },
                        motion_vector_scale: FfxFloatCoords2D {
                            x: f.motion_vector_scale.0,
                            y: f.motion_vector_scale.1,
                        },
                        render_size: FfxDimensions2D { width, height },
                        enable_sharpening: f.sharpen,
                        sharpness: f.sharpness,
                        frame_time_delta: f.frame_time_delta,
                        pre_exposure: f.pre_exposure,
                        reset: f.reset,
                        camera_near: f.camera_near,
                        camera_far: f.camera_far,
                        camera_fov_angle_vertical: f.fov,
                        view_space_to_meters_factor: f.view_space_to_meters,
                        flags: f.flags,
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            Op::Generate(g) => ffx_fsr3_upscaler_context_generate_reactive_mask(
                &mut context,
                &FfxFsr3UpscalerGenerateReactiveDescription {
                    command_list,
                    color_opaque_only: resource("opaque-only", false),
                    color_pre_upscale: resource("color", false),
                    out_reactive: resource("out-reactive", true),
                    render_size: FfxDimensions2D {
                        width: g.render.0,
                        height: g.render.1,
                    },
                    scale: g.scale,
                    cutoff_threshold: g.cutoff_threshold,
                    binary_value: g.binary_value,
                    flags: g.flags,
                },
            )
            .unwrap(),
            Op::Configure(_, _) => unreachable!(),
        }
        // The SDK ignores backend execution failures, so inspect the actual
        // boundary: a rejected bind group must fail the oracle case here.
        let error = backend.borrow_mut().take_job_error();
        assert!(error.is_none(), "GPU operation {index} failed: {error:?}");
        let encoder = backend
            .borrow_mut()
            .ffx_take_command_list_wgpu(command_list)
            .unwrap();
        gpu.queue.submit([encoder.finish()]);
        capture.save(&gpu.device);
    }
    ffx_fsr3_upscaler_context_destroy(&mut context).unwrap();
    events
}

fn run_case(
    gpu: &gpu::Gpu,
    name: &str,
    flags: u32,
    lut: bool,
    render: (u32, u32),
    display: (u32, u32),
) -> (compare::Comparison, PathBuf) {
    let directory = gpu::case_directory(name);
    let application = Application::new(
        gpu,
        render,
        display,
        flags & FFX_FSR3UPSCALER_ENABLE_DISPLAY_RESOLUTION_MOTION_VECTORS != 0,
    );
    let mut ops = Vec::new();
    for index in 0..5 {
        if index == 2 {
            ops.push(Op::Generate(support::generate(render, 15)));
        }
        let mut f = support::frame(index, RenderSize::Explicit(render.0, render.1));
        f.motion_vector_scale = (-(render.0 as f32), -(render.1 as f32));
        f.present |= support::EXPOSURE
            | support::REACTIVE
            | support::TRANSPARENCY_AND_COMPOSITION
            | support::SHARED;
        f.sharpen = index % 2 == 1;
        f.sharpness = index as f32 / 4.0;
        f.reset = index == 0 || index == 3;
        if index == 4 {
            f.flags = FFX_FSR3UPSCALER_DISPATCH_DRAW_DEBUG_VIEW;
        }
        if flags & FFX_FSR3UPSCALER_ENABLE_DEPTH_INVERTED != 0 {
            f.camera_near = f32::MAX;
            f.camera_far = 0.1;
        }
        ops.push(Op::Dispatch(f));
    }
    let case = Case {
        flags,
        max_render: render,
        display,
        color: render,
        ops,
    };
    let updates: Vec<Vec<(&str, Vec<u8>)>> = case
        .ops
        .iter()
        .enumerate()
        .map(|(index, _)| {
            vec![
                ("color", color(render, index, false)),
                ("opaque-only", color(render, index, true)),
            ]
        })
        .collect();
    let events = dispatch_case(gpu, &directory, name, lut, &application, &case, &updates);
    gpu::replay(&directory, &FSR3UPSCALER);
    let mut frame = 0usize;
    let mut epilogues = HashSet::new();
    for event in &events {
        if event[0] == "frame" {
            frame = event[1].as_u64().unwrap() as usize;
        }
        if event[0] == "compute" && event[1] == FfxFsr3UpscalerPass::LumaPyramid as u32 {
            let spd = event[6]
                .as_array()
                .unwrap()
                .iter()
                .find(|cb| cb[0] == "cbSPD")
                .unwrap();
            if spd[1][0].as_u64().unwrap() > 6 {
                epilogues.insert(frame);
            }
        }
    }
    // Normal wgpu math is diagnostic at these documented compiler/race
    // boundaries. Each caller independently requires the strict
    // accumulator controls, and the temporal suite requires exact strict
    // single-workgroup pyramid controls. Other outputs must remain exact.
    let corrected_depth = std::cell::OnceCell::new();
    let comparison = compare::compare(&directory, FSR3UPSCALER.stages, &|d| {
        if d.stage == "fsr3upscaler_prepare_inputs"
            && d.resource == "reconstructed-prev-nearest-depth"
            && (!render.0.is_multiple_of(8) || !render.1.is_multiple_of(8))
        {
            // Padded invocations in the original can scatter even into
            // active texels. Require the entire production depth image
            // to equal corrected HLSL, including every unaffected texel.
            let corrected = corrected_depth.get_or_init(|| {
                let pass = FfxFsr3UpscalerPass::PrepareInputs;
                assert!(strict_pass(&directory, pass).accepted());
                directory
                    .join(format!("strict-{}", pass as u32))
                    .join("metal-replay")
            });
            if fs::read(directory.join("wgpu").join(&d.path)).unwrap()
                == fs::read(corrected.join(&d.path)).unwrap()
            {
                return Ok("SDK-P45: entire depth image matches corrected HLSL");
            }
            return Err("reconstructed depth differs from corrected HLSL".into());
        }
        if matches!(
            d.stage.as_str(),
            "fsr3upscaler_accumulate" | "fsr3upscaler_accumulate_sharpen"
        ) && (d.resource == "output" || d.resource.starts_with("FSR3UPSCALER_InternalUpscaled"))
        {
            return Ok(
                "SDK-P22/P39–44: checked separately against the corrected HLSL with strict compilation",
            );
        }
        if d.stage == "fsr3upscaler_shading_change_pyramid" && d.resource == "FSR3UPSCALER_SpdMips"
        {
            return Ok("SDK-P22: strict one-workgroup pyramid control is exact");
        }
        if d.stage == "fsr3upscaler_luma_pyramid" && d.resource == "FSR3UPSCALER_FrameInfo" {
            let component = d.path.iter().next().unwrap().to_str().unwrap();
            let frame: usize = component.strip_prefix("frame-").unwrap().parse().unwrap();
            return Ok(if epilogues.contains(&frame) {
                "SDK-P14: cross-workgroup SPD publication is not guaranteed"
            } else {
                "SDK-P22: strict one-workgroup exposure-fold control is exact"
            });
        }
        Err("no declared SDK compiler/race exception covers this output".into())
    });
    println!("{}: {}", directory.display(), comparison.summary());
    let executed: HashSet<_> = events
        .iter()
        .filter(|e| e[0] == "compute")
        .map(|e| e[1].as_u64().unwrap() as usize)
        .collect();
    // The SDK's supported pass IDs end at GenerateReactive; TcrAutogenerate
    // is the deprecated identifier after it. This catches a scenario that
    // silently stops exercising sharpening, debug view or reactive generation.
    assert_eq!(
        executed,
        (0..=FfxFsr3UpscalerPass::GenerateReactive as usize).collect()
    );
    for pass in executed {
        assert!(
            comparison
                .dumps
                .get(FSR3UPSCALER.stages[pass])
                .is_some_and(|(total, _)| *total > 0),
            "missing output evidence for pass {pass}"
        );
    }
    (comparison, directory)
}

/// Hold the captured inputs fixed and compile both implementations with the
/// same Metal compiler, without fast math or contraction. This distinguishes
/// translation defects from the ordinary wgpu compilation's float evaluation.
fn strict_pass(directory: &Path, selected: FfxFsr3UpscalerPass) -> compare::Comparison {
    let selected = selected as u32;
    let events: Vec<Value> = fs::read_to_string(directory.join("cpp.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let event = events
        .iter()
        .find(|e| e[0] == "pipeline" && e[1] == selected)
        .unwrap();
    let options = event[2].as_u64().unwrap() as u32;
    let blob = ffx_get_permutation_blob_by_index(
        FfxEffect::Fsr3Upscaler,
        selected,
        FFX_BIND_COMPUTE_SHADER_STAGE,
        options,
    )
    .unwrap();
    let pipeline = pass::Pipeline {
        pass: selected,
        options,
        blob,
        root_constants: Vec::new(),
        samplers: Vec::new(),
    };
    let strict = directory.join(format!("strict-{selected}"));
    // DXC folds these divisions to multiplication by the rounded f32
    // reciprocal before SPIRV-Cross emits Metal. Apply those evidenced folds
    // only to the strict control, keeping the runtime WGSL SDK-shaped.
    let mut source = ffx_get_wgsl_source(&pipeline.blob)
        .unwrap()
        .replace("params.f4KVelocity / 20.0f", "params.f4KVelocity * 0.05f")
        .replace(
            "params.fFarthestDepthInMeters / 20.0f",
            "params.fFarthestDepthInMeters * 0.05f",
        );
    if selected == FfxFsr3UpscalerPass::LumaPyramid as u32 {
        // Original DXC Metal emits 100/12.5 as8 and moves the rounded
        // reciprocal of78/(0.65*100) ahead of the final division.
        source = source
            .replace("log2((Lavg * S) / K)", "log2(Lavg * 8.0f)")
            .replace(
                "return 1 / Lmax;",
                "return 0.833333313465118408203125f / ffxPow_f32_f32(2.0f, ExposureISO100);",
            );
    }
    if selected == FfxFsr3UpscalerPass::ShadingChangePyramid as u32
        || selected == FfxFsr3UpscalerPass::LumaPyramid as u32
    {
        // A single workgroup does not enter SPD's cross-workgroup epilogue.
        // Remove its unreachable buffer atomic operations so both strict
        // variants can use the SDK's native texture-counter binding table.
        assert!(
            events
                .iter()
                .filter(|e| e[0] == "compute" && e[1] == selected)
                .all(|e| e[2][0] == 1 && e[2][1] == 1)
        );
        source = source
            .replace(
                "*spdCounter = atomicAdd(&rw_spd_global_atomic[0], 1u);",
                "*spdCounter = 0u;",
            )
            .replace("atomicStore(&rw_spd_global_atomic[0], 0u);", "");
    }
    // Only the strict controls below use the corrections. Independent
    // negative controls always run the original SDK.
    const CORRECTED: sp_fidelity_oracle::Effect = sp_fidelity_oracle::Effect {
        name: "fsr3upscaler-sdk-p39-sdk-p40-sdk-p41-sdk-p42-sdk-p43-sdk-p44-sdk-p45",
        ..FSR3UPSCALER
    };
    let reference = if selected == FfxFsr3UpscalerPass::Accumulate as u32
        || selected == FfxFsr3UpscalerPass::AccumulateSharpen as u32
        || selected == FfxFsr3UpscalerPass::LumaInstability as u32
        || selected == FfxFsr3UpscalerPass::PrepareInputs as u32
    {
        &CORRECTED
    } else {
        &FSR3UPSCALER
    };
    let [port, original] = pass::strict_variants(reference, &pipeline, &source, &strict);
    gpu::link_case(directory, &strict, &["inputs", "wgpu-inputs"]);
    let trace = events
        .into_iter()
        .filter(|e| match e[0].as_str().unwrap() {
            "resource" | "frame" => true,
            "pipeline" | "compute" => e[1] == selected,
            _ => false,
        })
        .map(|e| e.to_string() + "\n")
        .collect::<String>();
    fs::write(strict.join("cpp.jsonl"), trace).unwrap();
    gpu::replay_strict(&strict, &port, &strict.join("wgpu"));
    gpu::replay_strict(&strict, &original, &strict.join("metal-replay"));
    let comparison = compare::compare(&strict, FSR3UPSCALER.stages, &|_| {
        Err("strict compilation must match".into())
    });
    println!("{}: {}", strict.display(), comparison.summary());
    comparison
}

#[test]
#[ignore = "needs Metal, clang++ and compiled FSR 3.1 shader variants"]
fn all_passes_match_hlsl_references_over_temporal_sequences() {
    temporal_sequences(|fp16| gpu::Gpu::new(fp16, None), "");
}

/// The same sequences on a device with only the core resource set's
/// features, as a browser's without `texture-formats-tier2` has: the
/// backend's core formats, buffer atomics and two-dispatch SPD against the
/// unchanged HLSL, each dump in the SDK's layout.
#[test]
#[ignore = "needs Metal, clang++ and compiled FSR 3.1 shader variants"]
fn all_passes_match_hlsl_references_over_temporal_sequences_on_the_core_resource_set() {
    temporal_sequences(gpu::Gpu::core, "-core");
}

/// The same sequences on a device with only the SDK-formats resource set's
/// features, as a browser's with `texture-formats-tier2` has: the SDK's
/// formats, buffer atomics and two-dispatch SPD.
#[test]
#[ignore = "needs Metal, clang++ and compiled FSR 3.1 shader variants"]
fn all_passes_match_hlsl_references_over_temporal_sequences_on_the_sdk_formats_resource_set() {
    temporal_sequences(gpu::Gpu::sdk_formats, "-sdk-formats");
}

fn temporal_sequences(device: fn(bool) -> gpu::Gpu, suffix: &str) {
    let mut maxima = BTreeMap::<String, f64>::new();
    let mut failures = Vec::new();
    for fp16 in [false, true] {
        let gpu = device(fp16);
        for (name, flags, render, display) in [
            (
                "one-group",
                FFX_FSR3UPSCALER_ENABLE_HIGH_DYNAMIC_RANGE | FFX_FSR3UPSCALER_ENABLE_AUTO_EXPOSURE,
                (64, 64),
                (64, 64),
            ),
            (
                "quality",
                FFX_FSR3UPSCALER_ENABLE_HIGH_DYNAMIC_RANGE,
                (86, 48),
                (129, 72),
            ),
            (
                "native",
                FFX_FSR3UPSCALER_ENABLE_DISPLAY_RESOLUTION_MOTION_VECTORS
                    | FFX_FSR3UPSCALER_ENABLE_MOTION_VECTORS_JITTER_CANCELLATION
                    | FFX_FSR3UPSCALER_ENABLE_DEPTH_INVERTED
                    | FFX_FSR3UPSCALER_ENABLE_DEPTH_INFINITE
                    | FFX_FSR3UPSCALER_ENABLE_AUTO_EXPOSURE,
                (129, 73),
                (129, 73),
            ),
        ] {
            let (comparison, directory) = run_case(
                &gpu,
                &format!("fsr3upscaler-{name}-fp16-{fp16}{suffix}"),
                flags,
                false,
                render,
                display,
            );
            for pass in [
                FfxFsr3UpscalerPass::Accumulate,
                FfxFsr3UpscalerPass::AccumulateSharpen,
            ] {
                let strict = strict_pass(&directory, pass);
                if !strict.accepted() {
                    failures.push(strict.summary());
                }
            }
            if render == (64, 64) {
                for pass in [
                    FfxFsr3UpscalerPass::LumaPyramid,
                    FfxFsr3UpscalerPass::ShadingChangePyramid,
                ] {
                    let strict = strict_pass(&directory, pass);
                    if !strict.accepted() {
                        failures.push(strict.summary());
                    }
                }
            }
            if let Some(serialized) = serialized_luma_pyramid(&directory) {
                println!("{}", serialized.summary());
                if !serialized.accepted() {
                    failures.push(serialized.summary());
                }
            }
            for d in &comparison.differences {
                maxima
                    .entry(format!("{}:{}:{fp16}", d.stage, d.resource))
                    .and_modify(|v| *v = v.max(d.maximum))
                    .or_insert(d.maximum);
            }
            println!("measured maxima: {maxima:?}");
            if !comparison.accepted() {
                failures.push(comparison.summary());
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The luma pyramid where SPD's epilogue runs (more than six mips), against
/// the unchanged HLSL with its tiles serialized through SPD's existing
/// workgroup offset, as frame interpolation's are: each original tile runs
/// as its own dispatch with the original counter and workgroup count, so
/// the last one's unchanged epilogue reads every tile's mip 5 (SDK-P14). The
/// port's epilogue is its second dispatch. The sequence runs from the case's
/// inputs, each pass reading what the Metal run wrote before it, so other
/// passes carry fast-math differences (SDK-P22) and are not compared, nor
/// are the mips below 5 of the SPD texture, which the shading-change pyramid
/// wrote the frame before. What the pyramid reduces must be exact: mip 5 and
/// the frame info's log and average luma. The frame info's exposure is
/// computed from that log luma by `ComputeAutoExposureFromLavg`, whose
/// constants DXC folds (SDK-P22; the strict one-workgroup control is exact).
/// `None` where no frame runs the epilogue.
fn serialized_luma_pyramid(directory: &Path) -> Option<compare::Comparison> {
    let luma_pyramid = FfxFsr3UpscalerPass::LumaPyramid as u32;
    let mut serialized = false;
    let mut trace = String::new();
    for line in fs::read_to_string(directory.join("cpp.jsonl"))
        .unwrap()
        .lines()
    {
        let event: Value = serde_json::from_str(line).unwrap();
        if event[0] == "compute" && event[1] == luma_pyramid {
            let cb = event[6]
                .as_array()
                .unwrap()
                .iter()
                .position(|cb| cb[0] == "cbSPD")
                .unwrap();
            // cbSPD: mips, numWorkGroups, workGroupOffset.xy, renderSize.xy.
            if event[6][cb][1][0].as_u64().unwrap() > 6 {
                assert_eq!(event[2][2], 1, "the luma pyramid is two-dimensional");
                for y in 0..event[2][1].as_u64().unwrap() {
                    for x in 0..event[2][0].as_u64().unwrap() {
                        let mut tile = event.clone();
                        tile[2] = json!([1, 1, 1]);
                        tile[6][cb][1][2] = (event[6][cb][1][2].as_u64().unwrap() + x).into();
                        tile[6][cb][1][3] = (event[6][cb][1][3].as_u64().unwrap() + y).into();
                        trace += &tile.to_string();
                        trace.push('\n');
                    }
                }
                serialized = true;
                continue;
            }
        }
        trace += line;
        trace.push('\n');
    }
    if !serialized {
        return None;
    }
    let serial = directory.join("serialized-original");
    gpu::link_case(directory, &serial, &["inputs", "wgpu"]);
    fs::write(serial.join("cpp.jsonl"), trace).unwrap();
    let luma_pyramid = FSR3UPSCALER.stages[luma_pyramid as usize];
    let sequence = gpu::run_sequence(&serial, &FSR3UPSCALER);
    Some(compare::compare(&sequence, FSR3UPSCALER.stages, &|d| {
        if d.stage != luma_pyramid {
            return Ok("SDK-P22 carried: each side reads its own earlier outputs");
        }
        if d.resource == "FSR3UPSCALER_SpdMips" && d.mip != 5 {
            return Ok("SDK-P22 carried: the shading-change pyramid's mips");
        }
        if d.resource == "FSR3UPSCALER_FrameInfo" {
            // FRAME_INFO_EXPOSURE is the texel's first float.
            let floats = |side: &str| fs::read(sequence.join(side).join(&d.path)).unwrap();
            if floats("wgpu")[4..] == floats("metal-replay")[4..] {
                return Ok("SDK-P22: the exposure of the same log luma, with DXC's folds");
            }
        }
        Err("the port's split pyramid must match the serialized original exactly".into())
    }))
}

/// All meaningful compile keys: HDR, motion-vector resolution, jitter,
/// inverted depth and Lanczos implementation, in each precision table.
/// Accumulate and accumulate-sharpen supply the sixth key bit themselves.
#[test]
#[ignore = "needs Metal, clang++ and all 128 compiled FSR 3.1 shader variants"]
fn all_meaningful_permutations_match_hlsl_references() {
    let mut failures = Vec::new();
    for fp16 in [false, true] {
        let gpu = gpu::Gpu::new(fp16, None);
        for key in 0..32 {
            let flag = |bit, value| if key & bit != 0 { value } else { 0 };
            let flags = flag(2, FFX_FSR3UPSCALER_ENABLE_HIGH_DYNAMIC_RANGE)
                | if key & 4 == 0 {
                    FFX_FSR3UPSCALER_ENABLE_DISPLAY_RESOLUTION_MOTION_VECTORS
                } else {
                    0
                }
                | flag(
                    8,
                    FFX_FSR3UPSCALER_ENABLE_MOTION_VECTORS_JITTER_CANCELLATION,
                )
                | flag(
                    16,
                    FFX_FSR3UPSCALER_ENABLE_DEPTH_INVERTED | FFX_FSR3UPSCALER_ENABLE_DEPTH_INFINITE,
                );
            let (comparison, directory) = run_case(
                &gpu,
                &format!("fsr3upscaler-key-{key:#04x}-fp16-{fp16}"),
                flags,
                key & 1 != 0,
                (129, 73),
                (129, 73),
            );
            for pass in [
                FfxFsr3UpscalerPass::Accumulate,
                FfxFsr3UpscalerPass::AccumulateSharpen,
            ] {
                let strict = strict_pass(&directory, pass);
                if !strict.accepted() {
                    failures.push(strict.summary());
                }
            }
            if !comparison.accepted() {
                failures.push(comparison.summary());
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// SDK-P40. Both implementations carry their own history. Sample an
/// analytic achromatic grating with one-pixel bars and bevels over a
/// striped HDR emitter. Flat depth, fixed exposure and zero motion or
/// masks isolate rectification from disocclusion and application policy.
#[test]
#[ignore = "needs Metal, clang++ and compiled FSR 3.1 shader variants"]
fn original_subpixel_bar_flashes_without_motion() {
    let name = "fsr3upscaler-subpixel";
    let directory = gpu::case_directory(name);
    let gpu = gpu::Gpu::new(false, None);
    let render = (32, 24);
    let display = (48, 36);
    let mut application = Application::new(&gpu, render, display, false);
    for input in &mut application.inputs {
        match input.name {
            "depth" => input.bytes = (0.3f32 / 200.0).to_le_bytes().repeat(32 * 24),
            "motion-vectors" | "reactive" | "transparency-and-composition" => input.bytes.fill(0),
            _ => continue,
        }
        gpu::upload(&gpu.queue, &input.texture, &input.bytes);
    }
    let mut ops = Vec::new();
    let mut updates = Vec::new();
    for frame in 0..72 {
        let mut f = support::frame(0, RenderSize::Explicit(render.0, render.1));
        f.present |= support::EXPOSURE
            | support::SHARED
            | support::REACTIVE
            | support::TRANSPARENCY_AND_COMPOSITION;
        f.motion_vector_scale = (-32.0, -24.0);
        f.camera_near = f32::MAX;
        f.camera_far = 0.3;
        f.reset = frame == 0;
        f.jitter = support::Jitter::Sequence(frame);
        ops.push(Op::Dispatch(f));
        let (jx, jy) = ffx_fsr3_upscaler_get_jitter_offset(frame, 18).unwrap();
        let color = image(render, |x, y| {
            let v = 18. - (y as f32 + 0.5 - jy) * 1.5;
            let u = (x as f32 + 0.5 - jx) * 1.5 - v * 0.005;
            let stripe = (v * 8.09 / 8.).rem_euclid(3.) < 1.5;
            let mut r: f32 = if stripe { 36. } else { 40. };
            for i in 0..6 {
                let d = (u - 6.) * 8.02 / 8. + 6. - (26.91 + 2.73 * i as f32);
                if (d + 1.2).abs() < 0.225 || (d - 1.2).abs() < 0.75 {
                    r = 0.4;
                }
            }
            for i in 0..6 {
                if (u - (26.91 + 2.73 * i as f32)).abs() < 0.5 {
                    r = 0.001;
                }
            }
            [r, r, r, 1.]
                .into_iter()
                .flat_map(|v| half(v).to_le_bytes())
                .collect()
        });
        updates.push(vec![("color", color)]);
    }
    let case = Case {
        flags: FFX_FSR3UPSCALER_ENABLE_HIGH_DYNAMIC_RANGE
            | FFX_FSR3UPSCALER_ENABLE_DEPTH_INVERTED
            | FFX_FSR3UPSCALER_ENABLE_DEPTH_INFINITE,
        max_render: render,
        display,
        color: render,
        ops,
    };
    dispatch_case(&gpu, &directory, name, false, &application, &case, &updates);
    let output = directory.join("original");
    gpu::run_strict_sequence(&directory, &FSR3UPSCALER.shaders(), &output);
    // Two cycles after settling. With eight source samples per display
    // pixel per cycle, no single sample should replace over 1/8 of the
    // full range in the accumulator's bounded HDR blend space.
    let worst_step = |output: &Path| {
        let mut last = [0.; 48];
        let mut peak = 0f64;
        for frame in 35..72 {
            let path = format!("frame-{frame}/fsr3upscaler_accumulate/output.mip-0.bin");
            let data = fs::read(output.join(path)).unwrap();
            for (x, prev) in last.iter_mut().enumerate().take(45).skip(22) {
                let offset = (18 * 48 + x) * 8;
                let r = compare::half(u16::from_le_bytes([data[offset], data[offset + 1]]));
                let now = r / (1. + r);
                assert!(now.is_finite());
                if frame > 35 {
                    peak = peak.max((now - *prev).abs());
                }
                *prev = now;
            }
        }
        peak
    };
    let original = worst_step(&output);
    let corrected = worst_step(&directory.join("wgpu"));
    eprintln!("original step {original}, WGSL step {corrected}");
    assert!(original > 1. / 8.);
    assert!(corrected < 1. / 8.);
}

/// Stationary Quality sampling, with no motion, masks, exposure changes or
/// renderer inputs. Both implementations build independent histories.
#[test]
#[ignore = "needs Metal, clang++ and compiled FSR 3.1 shader variants"]
fn stationary_filaments_and_affine_luma() {
    let name = "fsr3upscaler-stationary";
    let directory = gpu::case_directory(name);
    let gpu = gpu::Gpu::new(true, None);
    let render = (16, 12);
    let display = (24, 18);
    let mut application = Application::new(&gpu, render, display, false);
    for input in &mut application.inputs {
        match input.name {
            "depth" => input.bytes = 0.025f32.to_le_bytes().repeat(16 * 12),
            "motion-vectors" => input.bytes.fill(0),
            _ => continue,
        }
        gpu::upload(&gpu.queue, &input.texture, &input.bytes);
    }
    let mut ops = Vec::new();
    let mut updates = Vec::new();
    // Two cycles of filaments, one of just background, then two of the ramp.
    for tick in 0..90 {
        let mut f = support::frame(0, RenderSize::Explicit(16, 12));
        f.present |= support::EXPOSURE | support::SHARED;
        f.motion_vector_scale = (-16., -12.);
        f.camera_near = f32::MAX;
        f.camera_far = 0.1;
        f.frame_time_delta = 1000. / 60.;
        f.reset = tick == 0 || tick == 54;
        f.jitter = support::Jitter::Sequence(tick);
        ops.push(Op::Dispatch(f));
        let (dx, dy) = ffx_fsr3_upscaler_get_jitter_offset(tick, 18).unwrap();
        let color = image(render, |i, j| {
            let x = i as f32 + 0.5 - dx;
            let y = j as f32 + 0.5 - dy;
            let rgba = if tick < 36 {
                let r = if (y - 6.75).abs() < 0.125 || (x - 10.5).abs() < 0.25 {
                    256.
                } else {
                    1. / 64.
                };
                [r, r * 0.5, r * 0.125, 1.]
            } else if tick < 54 {
                [1. / 64., 1. / 128., 1. / 512., 1.]
            } else {
                let v = 0.0625 + x / 64.;
                [v, v, v, 1.]
            };
            rgba.into_iter()
                .flat_map(|v| half(v).to_le_bytes())
                .collect()
        });
        updates.push(vec![("color", color)]);
    }
    let case = Case {
        flags: FFX_FSR3UPSCALER_ENABLE_HIGH_DYNAMIC_RANGE
            | FFX_FSR3UPSCALER_ENABLE_DEPTH_INVERTED
            | FFX_FSR3UPSCALER_ENABLE_DEPTH_INFINITE,
        max_render: render,
        display,
        color: render,
        ops,
    };
    dispatch_case(&gpu, &directory, name, false, &application, &case, &updates);
    assert!(strict_pass(&directory, FfxFsr3UpscalerPass::LumaInstability).accepted());
    let original = directory.join("original");
    gpu::run_strict_sequence(&directory, &FSR3UPSCALER.shaders(), &original);
    let mut original_departure = [0.; 18];
    let mut original_width_error = [0.; 2];
    for (reference, output) in [(true, original), (false, directory.join("wgpu"))] {
        let mut hue = 0f64;
        let mut min_channel = f64::INFINITY;
        let mut width_error = [0f64; 2];
        let mut departure = [0f64; 18];
        for tick in 0..54 {
            let bytes = fs::read(output.join(format!(
                "frame-{tick}/fsr3upscaler_accumulate/output.mip-0.bin"
            )))
            .unwrap();
            let mut width = [0f64; 2];
            for (i, px) in bytes.chunks_exact(8).enumerate() {
                let [r, g, b] =
                    [0, 2, 4].map(|c| compare::half(u16::from_le_bytes([px[c], px[c + 1]])));
                assert!(r.is_finite() && g.is_finite() && b.is_finite());
                if tick >= 36 {
                    departure[tick - 36] = departure[tick - 36].max((r - 1. / 64.).abs());
                    continue;
                }
                hue = hue.max((g - r * 0.5).abs().max((b - r * 0.125).abs()) / (1. + r));
                min_channel = min_channel.min(r.min(g).min(b));
                let coverage = (r / (1. + r.max(g).max(b)) - 1. / 65.) / (256. / 257. - 1. / 65.);
                if i < 24 {
                    width[0] += coverage;
                }
                if i % 24 == 0 {
                    width[1] += coverage;
                }
            }
            if (18..36).contains(&tick) {
                width_error[0] = width_error[0].max((width[0] - 0.75).abs());
                width_error[1] = width_error[1].max((width[1] - 0.375).abs());
            }
        }
        let mut luma = [0f64; 4];
        for tick in 72..90 {
            let dir = output.join(format!("frame-{tick}/fsr3upscaler_luma_instability"));
            let history = fs::read_dir(dir)
                .unwrap()
                .flatten()
                .find(|e| e.file_name().to_str().unwrap().contains("LumaHistory"))
                .unwrap();
            let bytes = fs::read(history.path()).unwrap();
            for (i, sample) in bytes.chunks_exact(2).enumerate() {
                let age = i % 4;
                let n = ((tick - age) % 18 + 1) as u32;
                let first = 1. - n.reverse_bits() as f64 / 4294967296.;
                let position = ((i / 4 % 16) as f64 + 0.5).clamp(first, first + 15.);
                let expected = 0.0625 + position / 64.;
                let actual = compare::half(u16::from_le_bytes(sample.try_into().unwrap()));
                assert!(actual.is_finite());
                luma[age] = luma[age].max((actual - expected).abs() / expected);
            }
        }
        eprintln!(
            "{} hue {hue}, minimum {min_channel}, width error {width_error:?}, departure {departure:?}, luma {luma:?}",
            output.display()
        );
        if reference {
            assert!(width_error[0] > 1.5 / 18. && luma[1] > 1. / 1024.);
            original_departure = departure;
            original_width_error = width_error;
        } else {
            assert!(hue <= 1. / 1024. && min_channel > 0.);
            for ((error, original), width) in width_error
                .into_iter()
                .zip(original_width_error)
                .zip([0.75, 0.375])
            {
                // AMD's error exceeds the width of an absent line, so also
                // require improvement over complete disappearance.
                assert!(error < original.min(width), "width {width}, error {error}");
            }
            assert!(
                departure
                    .iter()
                    .zip(original_departure)
                    .all(|(after, before)| *after < before)
            );
            assert!(luma.iter().all(|v| *v <= 1. / 1024.));
        }
    }
}

/// An invocation in the partial last workgroup must never project a
/// padding depth back onto the last valid column.
#[test]
#[ignore = "needs Metal, clang++ and compiled FSR 3.1 shader variants"]
fn padding_cannot_occlude_the_last_active_column() {
    let name = "fsr3upscaler-padded-depth";
    let directory = gpu::case_directory(name);
    let gpu = gpu::Gpu::new(false, None);
    let mut application = Application::new(&gpu, (16, 8), (16, 8), false);
    for input in &mut application.inputs {
        match input.name {
            "depth" => {
                input.bytes = image((16, 8), |x, _| {
                    (if x < 9 { 0.25f32 } else { 0.9 }).to_le_bytes().to_vec()
                })
            }
            "motion-vectors" => {
                input.bytes = image((16, 8), |x, _| {
                    [half(if x == 9 { 1. } else { 0. }), 0]
                        .into_iter()
                        .flat_map(u16::to_le_bytes)
                        .collect()
                })
            }
            _ => continue,
        }
        gpu::upload(&gpu.queue, &input.texture, &input.bytes);
    }
    let mut f = support::frame(0, RenderSize::Explicit(9, 8));
    f.present |= support::EXPOSURE | support::SHARED;
    f.motion_vector_scale = (-1., -1.);
    f.camera_near = f32::MAX;
    f.camera_far = 0.1;
    f.reset = true;
    let case = Case {
        flags: FFX_FSR3UPSCALER_ENABLE_DEPTH_INVERTED
            | FFX_FSR3UPSCALER_ENABLE_DEPTH_INFINITE
            | FFX_FSR3UPSCALER_ENABLE_DYNAMIC_RESOLUTION,
        max_render: (16, 8),
        display: (16, 8),
        color: (16, 8),
        ops: vec![Op::Dispatch(f)],
    };
    dispatch_case(
        &gpu,
        &directory,
        name,
        false,
        &application,
        &case,
        &[vec![]],
    );
    gpu::replay(&directory, &FSR3UPSCALER);
    assert!(strict_pass(&directory, FfxFsr3UpscalerPass::PrepareInputs).accepted());
    for (source, expected) in [("metal-replay", 0.9f32), ("wgpu", 0.25)] {
        let bytes = fs::read(directory.join(source).join(
            "frame-0/fsr3upscaler_prepare_inputs/reconstructed-prev-nearest-depth.mip-0.bin",
        ))
        .unwrap();
        for row in bytes.chunks_exact(16 * 4) {
            assert_eq!(
                f32::from_le_bytes(row[32..36].try_into().unwrap()),
                expected,
                "{source}"
            );
        }
    }
}

/// A cardinal filter must recover the texel at its centre, including when the
/// footprint extends outside the image. Probe both precision paths directly.
#[test]
#[ignore = "needs Metal and SHADER_F16"]
fn history_preserves_pixel_centres_and_viewport_edges() {
    let gpu = gpu::Gpu::new(true, None);
    probe_history(&gpu, 0);
    probe_history(
        &gpu,
        private::FSR3UPSCALER_SHADER_PERMUTATION_HDR_COLOR_INPUT,
    );
}

fn probe_history(gpu: &gpu::Gpu, options: u32) {
    let device = &gpu.device;
    let blob = ffx_get_permutation_blob_by_index(
        FfxEffect::Fsr3Upscaler,
        FfxFsr3UpscalerPass::Accumulate as u32,
        FFX_BIND_COMPUTE_SHADER_STAGE,
        private::FSR3UPSCALER_SHADER_PERMUTATION_ALLOW_FP16 | options,
    )
    .unwrap();
    let mut source = ffx_get_wgsl_source(&blob).unwrap();
    source.push_str(
        r#"
@group(0) @binding(31) var<storage,read_write> results: array<vec4f>;
// Native AA, static and fully accumulated, with zero jitter and no locks.
fn resolve(position: vec2i, history: vec3f) -> vec4f {
    var params: AccumulationPassCommonParams;
    var data: AccumulationPassData;
    params.iPxHrPos = position;
    params.fAccumulation = 1.0;
    params.fFarthestDepthInMeters = 4.0;
    data.fHistoryWeight = 1.0;
    data.fHistoryColor = RGBToYCoCg_f32x3(history);
    ComputeUpsampledColorAndWeight(params, &data);
    RectifyHistory(params, &data);
    Accumulate_AccumulationPassCommonParams_AccumulationPassData(params, &data);
    return vec4f(data.fHistoryColor, 1.0);
}
@compute @workgroup_size(8,8)
fn probe(@builtin(global_invocation_id) id: vec3u) {
    if (id.z == 18u) {
        if (any(id.xy != vec2u(0))) { return; }
        // A finite maximum half input must survive a nearly cardinal X
        // phase followed by a half-pixel vertical interpolation.
        let uv = vec2f(10.5 - 1.0/2048.0, 2.0) / vec2f(17, 8);
        results[1280] = vec4f(HistorySample16(uv, vec2i(17, 8)));
        results[1281] = HistoryWeights_f32(1.0 / 16384.0);
        var params: AccumulationPassCommonParams;
        var data: AccumulationPassData;
        params.fReprojectedHrUv = vec2f(16.5 / 17.0, 0.5);
        ReprojectHistoryColor(params, &data);
        results[1282] = vec4f(YCoCgToRGB_f32x3(data.fHistoryColor), data.fLock);
        results[1283] = resolve(vec2i(12, 5), vec3f(3.875, 1.75, 0.125));
        results[1284] = resolve(vec2i(9, 5), vec3f(3.0));
        results[1285] = resolve(vec2i(9, 5), vec3f(3.0, 3.001953125, 3.0));
        let mid = HistorySinCos(0.7853981633974483f);
        results[1286] = vec4f(mid, HistoryWeights_f32(0.5).yz);
        return;
    }
    if (id.z >= 2u) {
        let phase = (id.z - 2u) * 64u + id.y * 8u + id.x;
        let t = f32(phase) / 1024.0;
        results[256u + phase] = HistoryWeights_f32(t);
        return;
    }
    let centre = vec2f(id.xy) + 0.5;
    let edge = select(vec2f(0),vec2f(-0.25),id.xy == vec2u(0))
             + select(vec2f(0),vec2f(0.25),id.xy == vec2u(7));
    let uv = (centre + edge * f32(id.z)) / 8.0;
    let i = id.z * 128u + id.y * 8u + id.x;
    results[i] = HistorySample(uv, vec2i(8));
    results[i + 64u] = vec4f(HistorySample16(uv, vec2i(8)));
}
"#,
    );
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: None,
        layout: None,
        module: &module,
        entry_point: Some("probe"),
        compilation_options: Default::default(),
        cache: None,
    });
    let ramp = (0..64)
        .flat_map(|i| {
            let x = (i % 8 + 1) as f32;
            let y = (i / 8 + 1) as f32;
            [x, y, x * x, y * y]
        })
        .collect::<Vec<_>>();
    let history = texture(
        device,
        (17, 8),
        wgpu::TextureFormat::Rgba16Float,
        false,
        gpu.resource_set(),
    );
    // Keep the original 8x8 ramp at the left. The right side contains
    // the HDR impulse, mixed neighbourhood and a black padding column.
    let pixels = image((17, 8), |x, y| {
        let pixel = match (x, y) {
            (0..=7, _) => {
                let start = (y * 8 + x) as usize * 4;
                <[f32; 4]>::try_from(&ramp[start..start + 4]).unwrap()
            }
            (10, 0..=3) => [65504.; 4],
            (9, 5) => [4., 3., 2., 1.],
            (8..=10, 4..=6) => [2., 2., 2., 1.],
            (12, 5) => [4.03125, 0.03125, 0.03125, 1.],
            (11..=13, 4..=6) => [1.53125; 4],
            (15, _) => [0.5; 4],
            _ => [0.; 4],
        };
        pixel
            .into_iter()
            .flat_map(|v| half(v).to_le_bytes())
            .collect()
    });
    gpu::upload(&gpu.queue, &history, &pixels);
    let constants = private::Fsr3UpscalerConstants {
        render_size: [17, 8],
        upscale_size: [17, 8],
        previous_frame_upscale_size: [16, 8],
        downscale_factor: [1.; 2],
        delta_pre_exposure: 1.,
        ..Default::default()
    };
    let uniform = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (private::Fsr3UpscalerConstants::WORDS as u64 * 4).next_multiple_of(16),
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    gpu.queue.write_buffer(
        &uniform,
        0,
        &constants
            .words()
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    let result = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 1287 * 16,
        usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::STORAGE,
        mapped_at_creation: false,
    });
    let view = history.create_view(&Default::default());
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: sp_fidelity::shaders::FFX_WGSL_BINDING_OFFSET_CBV,
                resource: uniform.as_entire_binding(),
            },
            // Texel (0,0) of the ramp supplies unit exposure.
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 8,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 31,
                resource: result.as_entire_binding(),
            },
        ],
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(1, 1, 19);
    }
    use sp_fidelity_wgpu::readback::Readback;
    let readback = Readback::buffer(device, &mut encoder, &result);
    gpu.queue.submit([encoder.finish()]);
    let bytes = Readback::read_all(device, vec![readback]).remove(0);
    let (centres, rest) = bytes.split_at(256 * 16);
    let (weights, extra) = rest.split_at(1024 * 16);
    let extra = extra
        .chunks_exact(4)
        .map(|v| f32::from_le_bytes(v.try_into().unwrap()))
        .collect::<Vec<_>>();
    eprintln!(
        "options {options}: impulse, small angle, viewport, mixed colour, boundary pair, midpoint: {extra:?}"
    );
    assert!(extra[..4].iter().all(|v| *v == 65504.));
    assert!(extra[4..8].iter().all(|v| v.is_finite()) && extra[5] > 0.99999);
    assert_eq!(extra[8..12], [0.5; 4]);
    assert!(
        extra[14].is_finite() && extra[14] >= 0.03125,
        "blue below both the current and historical minimum"
    );
    // Every current blue is 2 and both history blues are 3. A one-ULP
    // green perturbation must not switch blue clipping on or off.
    let (a, b) = (extra[18], extra[22]);
    assert!((2.0..=3.0).contains(&a) && (2.0..=3.0).contains(&b));
    assert!((a - b).abs() <= 1.0 / 512.0, "blue jumped from {a} to {b}");
    // At pi/4 both components are 1/sqrt(2), and the two middle
    // Lanczos taps are equally distant from the sample.
    let ulp = f32::EPSILON * 0.5;
    for component in &extra[24..26] {
        assert!((*component - std::f32::consts::FRAC_1_SQRT_2).abs() <= ulp);
    }
    assert!((extra[24] - extra[25]).abs() <= ulp);
    assert!((extra[26] - extra[27]).abs() <= ulp);
    for (i, (word, expected)) in centres.chunks_exact(4).zip(ramp.iter().cycle()).enumerate() {
        let value = f32::from_le_bytes(word.try_into().unwrap());
        assert!(
            (value - expected).abs() <= expected / 4096.,
            "sample {} channel {}: {value} vs {expected}",
            i / 4,
            i % 4
        );
    }
    // Original HLSL's product of sincs in double precision. A sign,
    // reflection or phase error can still pass every cardinal sample.
    let sinc = |x: f64| if x == 0. { 1. } else { x.sin() / x };
    for (i, word) in weights.chunks_exact(4).enumerate() {
        let phase = i / 4;
        let d = i as i32 % 4 - 1;
        let x = std::f64::consts::PI * (f64::from(d) - phase as f64 / 1024.);
        let expected = sinc(x) * sinc(0.5 * x);
        let actual = f32::from_le_bytes(word.try_into().unwrap()) as f64;
        let tolerance = f32::EPSILON as f64 * 4.;
        assert!(
            (actual - expected).abs() <= tolerance,
            "phase {phase}, tap {d}: {actual} vs {expected}"
        );
    }
}
