use crate::quad::{TripleLayerQuadAllocatorTrait, Vertex};
use anyhow::anyhow;
use config::{ConfigHandle, GpuInfo, HsbTransform, WebGpuPowerPreference};
use frankenterm_alloc::resource_ledger::{
    GpuBufferPurpose, GpuResourceGuard, GpuResourceLedger, GpuTexturePurpose, texture_bytes,
};
use frankenterm_core::color_management::{SurfaceFormatGamut, SurfaceGamutClassification};
use frankenterm_core::display_pipeline::{
    ForcePresentSignals, PresentAction, ScanoutBlockReason, ScanoutEligibility, VrrMechanism,
    VrrPlatform, WaylandCompositor, X11WindowManager, decide_present, negotiate_vrr_support,
    should_force_present,
};
use frankenterm_core::display_platform_probe::{DisplayProbeResult, PlatformOs};
use frankenterm_core::gpu_pipeline_cache::{
    PipelineCacheVersion, cache_filename, derive_cache_key,
};
use frankenterm_core::sparse_texture_atlas::{
    GpuVendor, ResolvedSparseDecision, SparseDecision, SparseFeatureQuery, SparseOverride,
    should_enable_sparse,
};
use frankenterm_core::wayland_direct_scanout::{
    BufferFormat as DirectScanoutBufferFormat, DirectScanoutDecision,
    ScanoutFallback as DirectScanoutFallback, ScanoutInputs as DirectScanoutInputs,
    ScanoutSupport as DirectScanoutSupport, WaylandCompositor as DirectScanoutCompositor,
    evaluate_direct_scanout,
};
use frankenterm_gui::glyph_quad_staging::{
    GlyphQuadSoaBuffers, GlyphQuadStagingInstance, GlyphQuadStagingVertex,
    moonshot_instanced_glyph_quads_enabled as lib_moonshot_instanced_glyph_quads_enabled,
};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use wgpu::util::DeviceExt;
use window::bitmaps::{Texture2d, TextureRect, validate_texture_readback_request};
use window::color::LinearRgba;
use window::raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle,
    RawWindowHandle, WindowHandle,
};
use window::{BitmapImage, Dimensions, Rect, Window};

const WEBGPU_READBACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Runtime gate for the ft-3r0yk SoA glyph-quad experiment.
///
/// Default GUI and headless-render builds keep the classic direct-quad path
/// unless explicitly opted in through the env gate. The disable env var gives
/// operators an immediate fallback without a rebuild.
#[must_use]
pub fn moonshot_instanced_glyph_quads_enabled() -> bool {
    lib_moonshot_instanced_glyph_quads_enabled()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlyphQuadInstance {
    staging: GlyphQuadStagingInstance,
}

impl GlyphQuadInstance {
    #[must_use]
    pub fn new(
        position: [f32; 4],
        texture: TextureRect,
        fg_color: LinearRgba,
        alt_color: LinearRgba,
        mix_value: f32,
        hsv: Option<HsbTransform>,
        has_color: bool,
    ) -> Self {
        let hsv = hsv
            .map(|t| [t.hue, t.saturation, t.brightness])
            .unwrap_or([1.0, 1.0, 1.0]);
        Self {
            staging: GlyphQuadStagingInstance::new(
                position,
                [
                    texture.min_x(),
                    texture.max_x(),
                    texture.min_y(),
                    texture.max_y(),
                ],
                fg_color.into(),
                alt_color.into(),
                hsv,
                has_color,
                mix_value,
            ),
        }
    }
}

impl From<GlyphQuadStagingVertex> for Vertex {
    fn from(vertex: GlyphQuadStagingVertex) -> Self {
        Self {
            position: vertex.position,
            tex: vertex.tex,
            fg_color: vertex.fg_color,
            alt_color: vertex.alt_color,
            hsv: vertex.hsv,
            has_color: vertex.has_color,
            mix_value: vertex.mix_value,
        }
    }
}

/// Structure-of-arrays staging for the ft-3r0yk instanced glyph path.
///
/// The current live WebGPU draw loop still consumes expanded `Vertex` quads.
/// This batch is the reversible bridge: screen-line rendering records one
/// instance per glyph strip in SoA form, then expands once at the fallback
/// boundary. The next wiring step can upload these arrays directly as an
/// instance buffer and issue one draw per atlas page.
#[derive(Debug, Default)]
pub struct GlyphQuadSoaBatch {
    positions: Vec<[f32; 4]>,
    tex_rects: Vec<[f32; 4]>,
    fg_colors: Vec<[f32; 4]>,
    alt_colors: Vec<[f32; 4]>,
    hsv: Vec<[f32; 3]>,
    has_color: Vec<f32>,
    mix_values: Vec<f32>,
}

impl GlyphQuadSoaBatch {
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            positions: Vec::with_capacity(capacity),
            tex_rects: Vec::with_capacity(capacity),
            fg_colors: Vec::with_capacity(capacity),
            alt_colors: Vec::with_capacity(capacity),
            hsv: Vec::with_capacity(capacity),
            has_color: Vec::with_capacity(capacity),
            mix_values: Vec::with_capacity(capacity),
        }
    }

    pub fn push(&mut self, instance: GlyphQuadInstance) {
        self.positions.push(instance.staging.position);
        self.tex_rects.push(instance.staging.tex);
        self.fg_colors.push(instance.staging.fg_color);
        self.alt_colors.push(instance.staging.alt_color);
        self.hsv.push(instance.staging.hsv);
        self.has_color.push(instance.staging.has_color);
        self.mix_values.push(instance.staging.mix_value);
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.positions.is_empty()
    }

    fn buffers(&self) -> GlyphQuadSoaBuffers<'_> {
        GlyphQuadSoaBuffers {
            positions: &self.positions,
            tex_rects: &self.tex_rects,
            fg_colors: &self.fg_colors,
            alt_colors: &self.alt_colors,
            hsv: &self.hsv,
            has_color: &self.has_color,
            mix_values: &self.mix_values,
        }
    }

    pub fn extend_layer(&self, layers: &mut impl TripleLayerQuadAllocatorTrait, layer_num: usize) {
        if self.is_empty() {
            return;
        }

        layers.extend_with_glyph_quad_soa(layer_num, self.buffers());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebGpuSurfaceTextureError {
    Timeout,
    Occluded,
    Outdated,
    Lost,
    Validation,
}

impl fmt::Display for WebGpuSurfaceTextureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("webgpu surface texture acquisition timed out"),
            Self::Occluded => f.write_str("webgpu surface is occluded"),
            Self::Outdated => f.write_str("webgpu surface configuration is outdated"),
            Self::Lost => f.write_str("webgpu surface was lost"),
            Self::Validation => f.write_str("webgpu surface texture acquisition failed validation"),
        }
    }
}

impl std::error::Error for WebGpuSurfaceTextureError {}
const WEBGPU_PIPELINE_CACHE_WGPU_VERSION_LABEL: &str = "wgpu-30.0.1";
const WEBGPU_SHADER_SOURCE: &str = include_str!("../shader.wgsl");

// ft-6flqa: these presentation/scanout decision probes are kept compiled
// ahead of the runtime WebGPU present-path handoff.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebGpuDisplaySession {
    Wayland {
        compositor: Option<WaylandCompositor>,
    },
    X11 {
        window_manager: Option<X11WindowManager>,
        present_extension_available: bool,
    },
    Native,
    Unknown,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct WebGpuPresentProbeInputs<'a> {
    pub probe: &'a DisplayProbeResult,
    pub session: WebGpuDisplaySession,
    pub scanout: ScanoutEligibility,
    pub dedup_says_skip: bool,
    pub a11y_query_in_flight: bool,
    pub manual_flush_requested: bool,
    pub post_layout_change: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebGpuTearingFreeMode {
    Vsync,
    ImmediateTearingAllowed,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebGpuTearingFreeReason {
    InputLatencyCritical,
    NoRecentInput,
    UnsupportedPlatform,
    CompositorUnsupported,
    XPresentMissing,
    MacOsAlwaysVsync,
    ForcedPresent,
    DedupSkipped,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebGpuTearingFreeDecision {
    pub action: PresentAction,
    pub mode: WebGpuTearingFreeMode,
    pub reason: WebGpuTearingFreeReason,
}

#[allow(dead_code)]
impl WebGpuTearingFreeDecision {
    #[must_use]
    pub fn uses_immediate_present(self) -> bool {
        self.mode == WebGpuTearingFreeMode::ImmediateTearingAllowed
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct WebGpuTearingFreeInputs<'a> {
    pub present: WebGpuPresentProbeInputs<'a>,
    pub input_event_age: Option<Duration>,
    pub latency_critical_window: Duration,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct WebGpuDirectScanoutInputs<'a> {
    pub probe: &'a DisplayProbeResult,
    pub session: WebGpuDisplaySession,
    pub support: DirectScanoutSupport,
    pub fullscreen: bool,
    pub cursor_overlay_required: bool,
    pub partial_occlusion: bool,
    pub driver_known_broken: bool,
    pub compositor_advertised: &'a [DirectScanoutBufferFormat],
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebGpuDirectScanoutDecision {
    pub direct_scanout: DirectScanoutDecision,
    pub present_scanout: ScanoutEligibility,
}

#[allow(dead_code)]
impl WebGpuDirectScanoutDecision {
    #[must_use]
    pub fn should_submit_dmabuf(self) -> bool {
        matches!(self.direct_scanout, DirectScanoutDecision::Active { .. })
            && self.present_scanout.is_eligible()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebGpuPipelineCacheProbe {
    pub version: PipelineCacheVersion,
    pub cache_key: u64,
    pub cache_filename: String,
    pub arch_label: String,
    pub wgpu_version_label: &'static str,
    pub driver_label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebGpuSparseAtlasStartupProbe {
    pub vendor: GpuVendor,
    pub query: SparseFeatureQuery,
    pub override_: SparseOverride,
    pub decision: ResolvedSparseDecision,
}

#[must_use]
#[allow(dead_code)]
pub fn decide_webgpu_present_from_probe(inputs: WebGpuPresentProbeInputs<'_>) -> PresentAction {
    let (platform, wayland_compositor, x11_present_available) =
        webgpu_vrr_probe_inputs(inputs.probe.platform, inputs.session);
    let vrr = negotiate_vrr_support(platform, wayland_compositor, x11_present_available);
    let force_present = should_force_present(ForcePresentSignals {
        recording_active: inputs.probe.recording.forces_present(),
        a11y_query_in_flight: inputs.a11y_query_in_flight,
        manual_flush_requested: inputs.manual_flush_requested,
        post_layout_change: inputs.post_layout_change,
    });

    decide_present(vrr, inputs.scanout, inputs.dedup_says_skip, force_present)
}

#[must_use]
#[allow(dead_code)]
pub fn decide_webgpu_tearing_free_present(
    inputs: WebGpuTearingFreeInputs<'_>,
) -> WebGpuTearingFreeDecision {
    let action = decide_webgpu_present_from_probe(inputs.present);
    match action {
        PresentAction::Skip => {
            return WebGpuTearingFreeDecision {
                action,
                mode: WebGpuTearingFreeMode::Vsync,
                reason: WebGpuTearingFreeReason::DedupSkipped,
            };
        }
        PresentAction::ForcePresent { .. } => {
            return WebGpuTearingFreeDecision {
                action,
                mode: WebGpuTearingFreeMode::Vsync,
                reason: WebGpuTearingFreeReason::ForcedPresent,
            };
        }
        PresentAction::PresentNow { .. } => {}
    }

    let latency_critical = inputs
        .input_event_age
        .is_some_and(|age| age <= inputs.latency_critical_window);
    if !latency_critical {
        return WebGpuTearingFreeDecision {
            action,
            mode: WebGpuTearingFreeMode::Vsync,
            reason: WebGpuTearingFreeReason::NoRecentInput,
        };
    }

    let PresentAction::PresentNow { mechanism, .. } = action else {
        unreachable!("early return above handles non-PresentNow actions");
    };

    match (
        inputs.present.probe.platform,
        inputs.present.session,
        mechanism,
    ) {
        (
            PlatformOs::Linux,
            WebGpuDisplaySession::Wayland { .. },
            VrrMechanism::WpTearingControlV1,
        )
        | (PlatformOs::Linux, WebGpuDisplaySession::X11 { .. }, VrrMechanism::XPresentAsync) => {
            WebGpuTearingFreeDecision {
                action,
                mode: WebGpuTearingFreeMode::ImmediateTearingAllowed,
                reason: WebGpuTearingFreeReason::InputLatencyCritical,
            }
        }
        (PlatformOs::MacOs, _, _) => WebGpuTearingFreeDecision {
            action,
            mode: WebGpuTearingFreeMode::Vsync,
            reason: WebGpuTearingFreeReason::MacOsAlwaysVsync,
        },
        (
            PlatformOs::Linux,
            WebGpuDisplaySession::X11 {
                present_extension_available: false,
                ..
            },
            VrrMechanism::FixedRate,
        ) => WebGpuTearingFreeDecision {
            action,
            mode: WebGpuTearingFreeMode::Vsync,
            reason: WebGpuTearingFreeReason::XPresentMissing,
        },
        (PlatformOs::Linux, WebGpuDisplaySession::Wayland { .. }, VrrMechanism::FixedRate) => {
            WebGpuTearingFreeDecision {
                action,
                mode: WebGpuTearingFreeMode::Vsync,
                reason: WebGpuTearingFreeReason::CompositorUnsupported,
            }
        }
        _ => WebGpuTearingFreeDecision {
            action,
            mode: WebGpuTearingFreeMode::Vsync,
            reason: WebGpuTearingFreeReason::UnsupportedPlatform,
        },
    }
}

#[must_use]
#[allow(dead_code)]
pub fn decide_webgpu_direct_scanout(
    inputs: WebGpuDirectScanoutInputs<'_>,
) -> WebGpuDirectScanoutDecision {
    let compositor = webgpu_direct_scanout_compositor(inputs.probe.platform, inputs.session);
    let support = if compositor.is_some() {
        inputs.support
    } else {
        DirectScanoutSupport::Unknown
    };
    let direct_inputs = DirectScanoutInputs {
        compositor: compositor.unwrap_or(DirectScanoutCompositor::Sway),
        support,
        fullscreen: inputs.fullscreen,
        cursor_overlay_required: inputs.cursor_overlay_required,
        partial_occlusion: inputs.partial_occlusion,
        driver_known_broken: inputs.driver_known_broken,
        compositor_advertised: inputs.compositor_advertised.to_vec(),
    };
    let direct_scanout = evaluate_direct_scanout(&direct_inputs);
    let present_scanout = webgpu_present_scanout_eligibility(inputs.probe, direct_scanout);

    WebGpuDirectScanoutDecision {
        direct_scanout,
        present_scanout,
    }
}

#[must_use]
#[allow(dead_code)]
fn webgpu_vrr_probe_inputs(
    platform: PlatformOs,
    session: WebGpuDisplaySession,
) -> (VrrPlatform, Option<WaylandCompositor>, bool) {
    match platform {
        PlatformOs::MacOs => (VrrPlatform::MacOs, None, false),
        PlatformOs::Windows => (VrrPlatform::Windows, None, false),
        PlatformOs::Linux => match session {
            WebGpuDisplaySession::Wayland { compositor } => {
                (VrrPlatform::Wayland, compositor, false)
            }
            WebGpuDisplaySession::X11 {
                present_extension_available,
                ..
            } => (VrrPlatform::X11, None, present_extension_available),
            WebGpuDisplaySession::Native | WebGpuDisplaySession::Unknown => {
                (VrrPlatform::Wayland, None, false)
            }
        },
        PlatformOs::Other => (VrrPlatform::Wayland, None, false),
    }
}

#[must_use]
#[allow(dead_code)]
fn webgpu_direct_scanout_compositor(
    platform: PlatformOs,
    session: WebGpuDisplaySession,
) -> Option<DirectScanoutCompositor> {
    if platform != PlatformOs::Linux {
        return None;
    }

    match session {
        WebGpuDisplaySession::Wayland {
            compositor: Some(WaylandCompositor::Mutter),
        } => Some(DirectScanoutCompositor::Mutter),
        WebGpuDisplaySession::Wayland {
            compositor: Some(WaylandCompositor::Kwin),
        } => Some(DirectScanoutCompositor::Kwin),
        WebGpuDisplaySession::Wayland {
            compositor: Some(WaylandCompositor::Sway),
        } => Some(DirectScanoutCompositor::Sway),
        WebGpuDisplaySession::Wayland {
            compositor: Some(WaylandCompositor::Hyprland),
        } => Some(DirectScanoutCompositor::Hyprland),
        WebGpuDisplaySession::Wayland { .. }
        | WebGpuDisplaySession::X11 { .. }
        | WebGpuDisplaySession::Native
        | WebGpuDisplaySession::Unknown => None,
    }
}

#[must_use]
#[allow(dead_code)]
fn webgpu_present_scanout_eligibility(
    probe: &DisplayProbeResult,
    direct_scanout: DirectScanoutDecision,
) -> ScanoutEligibility {
    if probe.recording.forces_present() {
        return ScanoutEligibility::Blocked(ScanoutBlockReason::RecordingActive);
    }

    match direct_scanout {
        DirectScanoutDecision::Active { .. } => ScanoutEligibility::Eligible,
        DirectScanoutDecision::Fallback { cause } => ScanoutEligibility::Blocked(match cause {
            DirectScanoutFallback::NotFullscreen => ScanoutBlockReason::NotFullscreen,
            DirectScanoutFallback::CompositorUnsupported => ScanoutBlockReason::CompositorNoDmabuf,
            DirectScanoutFallback::FormatNegotiationFailed => {
                ScanoutBlockReason::BufferFormatNotSupported
            }
            DirectScanoutFallback::DriverBug => ScanoutBlockReason::VendorModifierNotAdvertised,
            DirectScanoutFallback::CursorOverlay | DirectScanoutFallback::PartialOcclusion => {
                ScanoutBlockReason::MultiPaneOverlayPresent
            }
        }),
    }
}

#[must_use]
pub fn build_webgpu_pipeline_cache_probe(
    adapter_info: &wgpu::AdapterInfo,
    ft_binary_hash: u64,
) -> WebGpuPipelineCacheProbe {
    let arch_label = webgpu_pipeline_cache_arch_label();
    let driver_label = webgpu_pipeline_cache_driver_label(adapter_info);
    let version = PipelineCacheVersion::new(
        webgpu_pipeline_cache_hash(&arch_label),
        webgpu_pipeline_cache_hash(WEBGPU_PIPELINE_CACHE_WGPU_VERSION_LABEL),
        webgpu_pipeline_cache_hash(&driver_label),
        webgpu_pipeline_cache_hash(WEBGPU_SHADER_SOURCE),
        ft_binary_hash,
    );
    let cache_key = derive_cache_key(version);
    let cache_filename = cache_filename(&arch_label, WEBGPU_PIPELINE_CACHE_WGPU_VERSION_LABEL);

    WebGpuPipelineCacheProbe {
        version,
        cache_key,
        cache_filename,
        arch_label,
        wgpu_version_label: WEBGPU_PIPELINE_CACHE_WGPU_VERSION_LABEL,
        driver_label,
    }
}

#[must_use]
fn webgpu_pipeline_cache_arch_label() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

#[must_use]
fn webgpu_pipeline_cache_driver_label(adapter_info: &wgpu::AdapterInfo) -> String {
    let driver_info = if adapter_info.driver_info.is_empty() {
        "unknown"
    } else {
        adapter_info.driver_info.as_str()
    };
    let driver = if adapter_info.driver.is_empty() {
        "unknown"
    } else {
        adapter_info.driver.as_str()
    };

    format!(
        "{:?}|{}|{}|vendor={:04x}|device={:04x}|{}",
        adapter_info.backend,
        driver,
        driver_info,
        adapter_info.vendor,
        adapter_info.device,
        adapter_info.name,
    )
}

#[must_use]
fn webgpu_pipeline_cache_hash(input: &str) -> u64 {
    const FNV_OFFSET_BASIS_64: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME_64: u64 = 0x100_0000_01b3;

    let mut hash = FNV_OFFSET_BASIS_64;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME_64);
    }
    hash
}

#[repr(C)]
#[derive(Copy, Clone, Default, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct ShaderUniform {
    pub foreground_text_hsb: [f32; 3],
    pub milliseconds: u32,
    pub projection: [[f32; 4]; 4],
    /// `text_gamma` / `text_contrast`: `TextCompositionUniforms::params`
    /// from `text_composition.rs`.
    pub text_composition: [f32; 4],
    // sampler2D atlas_nearest_sampler;
    // sampler2D atlas_linear_sampler;
}

const GLYPH_QUAD_INSTANCE_POSITION_ATTRIBS: [wgpu::VertexAttribute; 1] =
    wgpu::vertex_attr_array![0 => Float32x4];
const GLYPH_QUAD_INSTANCE_TEX_ATTRIBS: [wgpu::VertexAttribute; 1] =
    wgpu::vertex_attr_array![1 => Float32x4];
const GLYPH_QUAD_INSTANCE_FG_ATTRIBS: [wgpu::VertexAttribute; 1] =
    wgpu::vertex_attr_array![2 => Float32x4];
const GLYPH_QUAD_INSTANCE_ALT_ATTRIBS: [wgpu::VertexAttribute; 1] =
    wgpu::vertex_attr_array![3 => Float32x4];
const GLYPH_QUAD_INSTANCE_HSV_ATTRIBS: [wgpu::VertexAttribute; 1] =
    wgpu::vertex_attr_array![4 => Float32x3];
const GLYPH_QUAD_INSTANCE_HAS_COLOR_ATTRIBS: [wgpu::VertexAttribute; 1] =
    wgpu::vertex_attr_array![5 => Float32];
const GLYPH_QUAD_INSTANCE_MIX_VALUE_ATTRIBS: [wgpu::VertexAttribute; 1] =
    wgpu::vertex_attr_array![6 => Float32];

fn glyph_quad_instance_buffer_layouts() -> [wgpu::VertexBufferLayout<'static>; 7] {
    [
        glyph_quad_instance_buffer_layout::<[f32; 4]>(&GLYPH_QUAD_INSTANCE_POSITION_ATTRIBS),
        glyph_quad_instance_buffer_layout::<[f32; 4]>(&GLYPH_QUAD_INSTANCE_TEX_ATTRIBS),
        glyph_quad_instance_buffer_layout::<[f32; 4]>(&GLYPH_QUAD_INSTANCE_FG_ATTRIBS),
        glyph_quad_instance_buffer_layout::<[f32; 4]>(&GLYPH_QUAD_INSTANCE_ALT_ATTRIBS),
        glyph_quad_instance_buffer_layout::<[f32; 3]>(&GLYPH_QUAD_INSTANCE_HSV_ATTRIBS),
        glyph_quad_instance_buffer_layout::<f32>(&GLYPH_QUAD_INSTANCE_HAS_COLOR_ATTRIBS),
        glyph_quad_instance_buffer_layout::<f32>(&GLYPH_QUAD_INSTANCE_MIX_VALUE_ATTRIBS),
    ]
}

fn glyph_quad_instance_buffer_layout<T>(
    attributes: &'static [wgpu::VertexAttribute],
) -> wgpu::VertexBufferLayout<'static> {
    wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<T>() as wgpu::BufferAddress,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes,
    }
}

pub struct WebGpuGlyphQuadInstanceBuffers {
    pub positions: wgpu::Buffer,
    pub tex_rects: wgpu::Buffer,
    pub fg_colors: wgpu::Buffer,
    pub alt_colors: wgpu::Buffer,
    pub hsv: wgpu::Buffer,
    pub has_color: wgpu::Buffer,
    pub mix_values: wgpu::Buffer,
    pub instance_count: u32,
}

/// An owned swapchain image acquired before CPU geometry construction.
///
/// The wrapper is intentionally not `Clone`: exactly one render attempt owns
/// presentation or discard of the surface texture.
pub(crate) struct AcquiredWebGpuFrame {
    pub(crate) texture: wgpu::SurfaceTexture,
    pub(crate) suboptimal: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SurfaceConfigureOutcome {
    Ready,
    DeferredZeroExtent,
}

pub struct WebGpuState {
    pub adapter_info: wgpu::AdapterInfo,
    pub downlevel_caps: wgpu::DownlevelCapabilities,
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    surface: RefCell<wgpu::Surface<'static>>,
    pub device: wgpu::Device,
    pub queue: Arc<wgpu::Queue>,
    pub config: RefCell<wgpu::SurfaceConfiguration>,
    pub dimensions: RefCell<Dimensions>,
    pub render_pipeline: wgpu::RenderPipeline,
    pub glyph_quad_instance_render_pipeline: Option<wgpu::RenderPipeline>,
    shader_uniform_buffer: wgpu::Buffer,
    _shader_uniform_ledger: GpuResourceGuard,
    /// One ledger entry per configured swapchain drawable (ft-yccm0.1.7).
    drawable_ledger: RefCell<Vec<GpuResourceGuard>>,
    shader_uniform_bind_group: wgpu::BindGroup,
    #[allow(dead_code)]
    shader_uniform_bind_group_layout: wgpu::BindGroupLayout,
    pub texture_bind_group_layout: wgpu::BindGroupLayout,
    pub texture_nearest_sampler: wgpu::Sampler,
    pub texture_linear_sampler: wgpu::Sampler,
    needs_force_configure: Cell<bool>,
    /// Alpha modes the current surface supports.
    surface_alpha_modes: RefCell<Vec<wgpu::CompositeAlphaMode>>,
    /// The window draws no translucent pixels; see `set_opaque_content`.
    opaque_content: Cell<bool>,
    /// The window is hidden and its surface is held at [`PARKED_EXTENT`];
    /// see `park_surface`.
    parked: Cell<bool>,
    pub handle: RawHandlePair,
}

/// The surface extent of a parked (hidden) window. Configuring it releases
/// the layer's window-size drawables (ft-34at5).
const PARKED_EXTENT: (u32, u32) = (1, 1);

/// One adapter search: the backends to look in, and whether a software
/// adapter is refused so that the next attempt can still find a GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BackendAttempt {
    backends: wgpu::Backends,
    hardware_only: bool,
}

const EVERY_BACKEND: [BackendAttempt; 1] = [BackendAttempt {
    backends: wgpu::Backends::all(),
    hardware_only: false,
}];
const DIRECT3D_12_FIRST: [BackendAttempt; 2] = [
    BackendAttempt {
        backends: wgpu::Backends::DX12,
        hardware_only: true,
    },
    EVERY_BACKEND[0],
];

/// The adapter searches WebGpu makes, in order. Windows starts with
/// Direct3D 12, its native API. Among adapters of one type wgpu ranks Vulkan
/// ahead of Direct3D 12, and on SurfaceBookJE the Intel UHD 620 Vulkan driver
/// (30.0.101.1339) crashed the GUI with an access violation right after
/// adapter selection, while the same GPU renders on Direct3D 12.
///
/// The Direct3D 12 search refuses the software adapter (WARP): wgpu's
/// Direct3D 12 backend lists it, and skips some GPUs (Haswell) entirely, so
/// on such a machine the search across every backend must still run and
/// find the GPU there. A configured `webgpu_preferred_adapter` is looked up
/// among every backend, so an explicit choice (Vulkan, say) still holds, and
/// `webgpu_force_fallback_adapter` asks for software rendering on purpose.
fn backend_attempts(preferred_adapter: bool, force_fallback: bool) -> &'static [BackendAttempt] {
    if cfg!(windows) && !preferred_adapter && !force_fallback {
        &DIRECT3D_12_FIRST
    } else {
        &EVERY_BACKEND
    }
}

#[derive(Clone, Copy)]
pub struct RawHandlePair {
    window: RawWindowHandle,
    display: RawDisplayHandle,
}

impl RawHandlePair {
    fn new(window: &Window) -> Self {
        Self {
            window: window.window_handle().expect("window handle").as_raw(),
            display: window.display_handle().expect("display handle").as_raw(),
        }
    }
}

impl HasWindowHandle for RawHandlePair {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        unsafe { Ok(WindowHandle::borrow_raw(self.window)) }
    }
}

impl HasDisplayHandle for RawHandlePair {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        unsafe { Ok(DisplayHandle::borrow_raw(self.display)) }
    }
}

pub struct WebGpuTexture {
    texture: wgpu::Texture,
    width: u32,
    height: u32,
    device: wgpu::Device,
    queue: Arc<wgpu::Queue>,
}

impl std::ops::Deref for WebGpuTexture {
    type Target = wgpu::Texture;
    fn deref(&self) -> &Self::Target {
        &self.texture
    }
}

impl Texture2d for WebGpuTexture {
    fn write(&self, rect: Rect, im: &dyn BitmapImage) {
        let (im_width, im_height) = im.image_dimensions();

        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: rect.min_x() as u32,
                    y: rect.min_y() as u32,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            im.pixel_data_slice(),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(im_width as u32 * 4),
                rows_per_image: Some(im_height as u32),
            },
            wgpu::Extent3d {
                width: im_width as u32,
                height: im_height as u32,
                depth_or_array_layers: 1,
            },
        );
    }

    fn read(&self, rect: Rect, im: &mut dyn BitmapImage) -> anyhow::Result<()> {
        let request = validate_texture_readback_request(self.width(), self.height(), rect, im)?;
        if request.width == 0 || request.height == 0 {
            return Ok(());
        }

        let bytes_per_row = padded_readback_bytes_per_row(request.width);
        let buffer_size = bytes_per_row as u64 * request.height as u64;
        let readback_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("WebGpuTexture readback"),
            size: buffer_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        // Accounted for as long as the buffer lives in this call.
        let _readback_ledger =
            GpuResourceLedger::global().track_buffer(GpuBufferPurpose::Readback, buffer_size);

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("WebGpuTexture readback encoder"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: request.left,
                    y: request.top,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback_buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(request.height),
                },
            },
            wgpu::Extent3d {
                width: request.width,
                height: request.height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(Some(encoder.finish()));

        let slice = readback_buffer.slice(..buffer_size);
        let (sender, receiver) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });

        // wgpu 25 removed caller-specified timeouts from PollType::Wait, so
        // preserve FrankenTerm's 5-second readback deadline with a bounded poll loop.
        let read_result = (|| {
            wait_for_webgpu_readback_map(
                WEBGPU_READBACK_TIMEOUT,
                Duration::from_millis(10),
                || {
                    self.device
                        .poll(wgpu::PollType::Poll)
                        .map_err(|err| anyhow!("polling webgpu readback failed: {err:?}"))?;
                    Ok(())
                },
                |poll_interval| receiver.recv_timeout(poll_interval),
                Instant::now,
            )?;

            let data = slice
                .get_mapped_range()
                .map_err(|err| anyhow!("accessing mapped webgpu readback failed: {err:?}"))?;
            // wgpu requires 256-byte row alignment for copy-to-buffer, but the
            // BitmapImage contract is tightly packed RGBA bytes.
            copy_padded_readback_to_image(&data, bytes_per_row as usize, im);
            Ok(())
        })();
        // Release the mapping (or cancel a pending map after timeout) on both
        // success and error, after any mapped view has been dropped.
        readback_buffer.unmap();
        read_result
    }

    fn width(&self) -> usize {
        self.width as usize
    }

    fn height(&self) -> usize {
        self.height as usize
    }
}

impl WebGpuTexture {
    pub fn new(width: u32, height: u32, state: &WebGpuState) -> anyhow::Result<Self> {
        let limit = state.device.limits().max_texture_dimension_2d;

        if width > limit || height > limit {
            // Ideally, wgpu would have a fallible create_texture method,
            // but it doesn't: instead it will panic if the requested
            // dimension is too large.
            // So we check the limit ourselves here.
            // <https://github.com/wezterm/wezterm/issues/3713>
            anyhow::bail!(
                "texture dimensions {width}x{height} exceed the \
                 max dimension {limit} supported by your GPU"
            );
        }

        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let view_formats = if state
            .downlevel_caps
            .flags
            .contains(wgpu::DownlevelFlags::SURFACE_VIEW_FORMATS)
        {
            select_view_formats_for_format(format)
        } else {
            vec![]
        };
        let texture = state.device.create_texture(&wgpu::TextureDescriptor {
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            label: Some("Texture Atlas"),
            view_formats: &view_formats,
            texture_binding_view_dimension: None,
        });
        Ok(Self {
            texture,
            width,
            height,
            device: state.device.clone(),
            queue: Arc::clone(&state.queue),
        })
    }
}

/// Ledger entries for the swapchain drawables `config` asks for (ft-yccm0.1.7).
///
/// wgpu-core clamps `desired_maximum_frame_latency` to the backend's range
/// (Metal: 1..=3) and wgpu-hal's Metal surface sets the layer's
/// `maximumDrawableCount` to that latency + 1, each drawable being
/// `width x height` texels of the surface format. This is the configured
/// swapchain, not a measurement of what Core Animation has allocated so far.
fn ledger_configured_drawables(config: &wgpu::SurfaceConfiguration) -> Vec<GpuResourceGuard> {
    let count = config.desired_maximum_frame_latency.clamp(1, 3) + 1;
    let bytes_per_texel = u64::from(config.format.block_copy_size(None).unwrap_or(4));
    let bytes = texture_bytes(
        u64::from(config.width),
        u64::from(config.height),
        bytes_per_texel,
    );
    (0..count)
        .map(|_| GpuResourceLedger::global().track_texture(GpuTexturePurpose::Drawable, bytes))
        .collect()
}

/// Compute the aligned row pitch required by wgpu copy-to-buffer readback for
/// tightly packed RGBA8 pixels.
fn padded_readback_bytes_per_row(width: u32) -> u32 {
    let unpadded = width.saturating_mul(4);
    let alignment = u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    if unpadded == 0 {
        0
    } else {
        let aligned = u64::from(unpadded).div_ceil(alignment) * alignment;
        let max_aligned = (u64::from(u32::MAX) / alignment) * alignment;
        aligned.min(max_aligned) as u32
    }
}

fn wait_for_webgpu_readback_map<E, TPoll, TRecv, TNow>(
    timeout: Duration,
    poll_interval: Duration,
    mut poll: TPoll,
    mut recv: TRecv,
    mut now: TNow,
) -> anyhow::Result<()>
where
    E: std::fmt::Debug,
    TPoll: FnMut() -> anyhow::Result<()>,
    TRecv: FnMut(Duration) -> Result<Result<(), E>, mpsc::RecvTimeoutError>,
    TNow: FnMut() -> Instant,
{
    let start = now();
    let deadline = start.checked_add(timeout).unwrap_or(start);
    loop {
        poll()?;

        match recv(poll_interval) {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(err)) => {
                return Err(anyhow!("mapping webgpu readback buffer failed: {err:?}"));
            }
            Err(mpsc::RecvTimeoutError::Timeout) if now() < deadline => continue,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(anyhow!("timed out waiting for webgpu readback mapping"));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(anyhow!(
                    "webgpu readback mapping callback disconnected before completion"
                ));
            }
        }
    }
}

/// Strip per-row readback padding and populate the destination image with
/// tightly packed RGBA bytes.
fn copy_padded_readback_to_image(
    padded_data: &[u8],
    padded_bytes_per_row: usize,
    dest: &mut dyn BitmapImage,
) {
    let (width, height) = dest.image_dimensions();
    let unpadded_bytes_per_row = width * 4;

    for row in 0..height {
        let src_offset = row * padded_bytes_per_row;
        let dst_offset = row * unpadded_bytes_per_row;
        dest.pixel_data_slice_mut()[dst_offset..dst_offset + unpadded_bytes_per_row]
            .copy_from_slice(&padded_data[src_offset..src_offset + unpadded_bytes_per_row]);
    }
}

pub fn adapter_info_to_gpu_info(info: wgpu::AdapterInfo) -> GpuInfo {
    GpuInfo {
        name: info.name,
        vendor: Some(info.vendor),
        device: Some(info.device),
        device_type: format!("{:?}", info.device_type),
        driver: if info.driver.is_empty() {
            None
        } else {
            Some(info.driver)
        },
        driver_info: if info.driver_info.is_empty() {
            None
        } else {
            Some(info.driver_info)
        },
        backend: format!("{:?}", info.backend),
    }
}

#[must_use]
pub fn classify_sparse_atlas_vendor(info: &wgpu::AdapterInfo) -> GpuVendor {
    let blob = sparse_adapter_info_blob(info);
    match info.vendor {
        0x10de => GpuVendor::Nvidia,
        0x1002 | 0x1022 => GpuVendor::AmdGcn1Plus,
        0x106b => GpuVendor::AppleSilicon,
        0x8086 => classify_intel_sparse_vendor(&blob),
        _ if blob.contains("apple m") || blob.contains("apple gpu") || blob.contains("agx") => {
            GpuVendor::AppleSilicon
        }
        _ if blob.contains("nvidia") || blob.contains("geforce") || blob.contains("rtx") => {
            GpuVendor::Nvidia
        }
        _ if blob.contains("amd") || blob.contains("radeon") => GpuVendor::AmdGcn1Plus,
        _ if blob.contains("intel") => classify_intel_sparse_vendor(&blob),
        _ => GpuVendor::Other,
    }
}

fn classify_intel_sparse_vendor(blob: &str) -> GpuVendor {
    if blob.contains("tiger lake")
        || blob.contains("iris xe")
        || blob.contains("xe graphics")
        || blob.contains("arc")
        || blob.contains("alder lake")
        || blob.contains("raptor lake")
        || blob.contains("meteor lake")
        || blob.contains("lunar lake")
        || blob.contains("battle mage")
    {
        GpuVendor::IntelTigerLakePlus
    } else {
        GpuVendor::IntelOlder
    }
}

fn sparse_adapter_info_blob(info: &wgpu::AdapterInfo) -> String {
    format!(
        "{} {} {} {:?} {:04x} {:04x}",
        info.name, info.driver, info.driver_info, info.backend, info.vendor, info.device,
    )
    .to_ascii_lowercase()
}

#[must_use]
pub fn sparse_feature_query_from_limits(limits: &wgpu::Limits) -> SparseFeatureQuery {
    SparseFeatureQuery {
        // wgpu exposes texture-array limits, but not a portable
        // sparse-residency capability bit or tile-commit API. Keep
        // Auto conservative so the substrate routes to the flat atlas
        // until a backend-specific sparse path is actually available.
        sparse_residency_available: false,
        texture_array_available: limits.max_texture_array_layers > 1,
        max_array_layers: limits.max_texture_array_layers,
        max_texture_2d_dim: limits.max_texture_dimension_2d,
    }
}

#[must_use]
pub fn build_sparse_atlas_startup_probe(
    info: &wgpu::AdapterInfo,
    limits: &wgpu::Limits,
    override_: SparseOverride,
) -> WebGpuSparseAtlasStartupProbe {
    let vendor = classify_sparse_atlas_vendor(info);
    let query = sparse_feature_query_from_limits(limits);
    let decision = should_enable_sparse(vendor, query, override_);
    WebGpuSparseAtlasStartupProbe {
        vendor,
        query,
        override_,
        decision,
    }
}

async fn compute_compatibility_list(
    instance: &wgpu::Instance,
    backends: wgpu::Backends,
    surface: &wgpu::Surface<'_>,
) -> Vec<String> {
    instance
        .enumerate_adapters(backends)
        .await
        .into_iter()
        .map(|a| {
            let info = adapter_info_to_gpu_info(a.get_info());
            let compatible = a.is_surface_supported(&surface);
            format!(
                "{}, compatible={}",
                info.to_string(),
                if compatible { "yes" } else { "NO" }
            )
        })
        .collect()
}

fn select_surface_format(formats: &[wgpu::TextureFormat]) -> anyhow::Result<wgpu::TextureFormat> {
    let first = formats
        .first()
        .copied()
        .ok_or_else(|| anyhow!("surface capability format list should not be empty"))?;
    let preferred_srgb = first.add_srgb_suffix();
    Ok(if formats.contains(&preferred_srgb) {
        preferred_srgb
    } else {
        first
    })
}

/// Classify the chosen surface format's color space (ft-mpc9b.10.3).
///
/// This is the **observability** half of the color-management
/// foundation: the per-display ICC integration beads under
/// `ft-mpc9b.10` will swap the renderer's color path; until then,
/// emitting the gamut at startup gives the fixture in
/// `crates/frankenterm-core/tests/color_regression_fixture.rs`
/// (and any future telemetry consumer) a stable observation point.
///
/// The classifier mirrors `wgpu::TextureFormat`'s `Debug`
/// representation by name to avoid taking a `wgpu` dependency from
/// `frankenterm-core` — the table lives at
/// `crate::color_management::SurfaceFormatGamut`.
fn classify_surface_color_space(format: wgpu::TextureFormat) -> SurfaceGamutClassification {
    SurfaceFormatGamut::classify(&format!("{format:?}"))
}

fn select_view_formats_for_format(format: wgpu::TextureFormat) -> Vec<wgpu::TextureFormat> {
    let srgb = format.add_srgb_suffix();
    let linear = format.remove_srgb_suffix();
    if srgb == linear {
        vec![format]
    } else {
        vec![srgb, linear]
    }
}

fn select_surface_view_formats(
    format: wgpu::TextureFormat,
    downlevel_caps: &wgpu::DownlevelCapabilities,
) -> Vec<wgpu::TextureFormat> {
    if downlevel_caps
        .flags
        .contains(wgpu::DownlevelFlags::SURFACE_VIEW_FORMATS)
    {
        select_view_formats_for_format(format)
    } else {
        vec![]
    }
}

fn clamp_surface_dimension_for_configuration(value: usize) -> u32 {
    value.max(1).min(u32::MAX as usize) as u32
}

fn initial_surface_extent(dimensions: Dimensions) -> (u32, u32) {
    (
        clamp_surface_dimension_for_configuration(dimensions.pixel_width),
        clamp_surface_dimension_for_configuration(dimensions.pixel_height),
    )
}

fn resize_surface_extent(dimensions: Dimensions) -> (u32, u32) {
    (
        dimensions.pixel_width.min(u32::MAX as usize) as u32,
        dimensions.pixel_height.min(u32::MAX as usize) as u32,
    )
}

fn should_configure_surface(
    previous_requested: (u32, u32),
    configured: (u32, u32),
    requested: (u32, u32),
    force: bool,
) -> bool {
    force || configured != requested || previous_requested.0 == 0 || previous_requested.1 == 0
}

/// `opaque`: the window draws no translucent pixels. On Metal, wgpu sets the
/// CAMetalLayer's opaque flag from this mode, as the Metal front end sets it
/// for the same windows, so the compositor need not blend the layer. It does
/// not make the window shadow cheaper: with three shadowed windows presenting
/// at 56 fps, WindowServer's GPU share was the same with an opaque layer
/// (28.7%) as without (28.8%), and 6.1% with the shadow disabled
/// (ft-yccm0.7, mac-mini-old, 2026-10-14).
fn select_composite_alpha_mode(
    alpha_modes: &[wgpu::CompositeAlphaMode],
    opaque: bool,
) -> wgpu::CompositeAlphaMode {
    if opaque && alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque) {
        wgpu::CompositeAlphaMode::Opaque
    } else if alpha_modes.contains(&wgpu::CompositeAlphaMode::PostMultiplied) {
        wgpu::CompositeAlphaMode::PostMultiplied
    } else if alpha_modes.contains(&wgpu::CompositeAlphaMode::PreMultiplied) {
        wgpu::CompositeAlphaMode::PreMultiplied
    } else {
        wgpu::CompositeAlphaMode::Auto
    }
}

impl WebGpuState {
    /// Read the Metal host clock in nanoseconds, not a GPU completion time.
    /// wgpu-hal 30's Metal PresentationTimer scales mach_absolute_time by
    /// mach_timebase_info. SCK displayTime uses the same Mach tick origin;
    /// its observer must apply that timebase before comparing these values.
    pub(crate) fn native_submission_mach_ns(&self) -> Option<u128> {
        if !cfg!(target_os = "macos") || self.adapter_info.backend != wgpu::Backend::Metal {
            return None;
        }
        let timestamp = self.adapter.get_presentation_timestamp();
        (!timestamp.is_invalid() && timestamp.0 > 0).then_some(timestamp.0)
    }

    /// Opt-in host-side brackets for drawable waits and submission overhead.
    /// These timestamps never assert GPU completion or compositor visibility.
    pub(crate) fn profile_native_stage<T>(
        &self,
        stage: &'static str,
        work: impl FnOnce() -> T,
    ) -> T {
        let begin = if log::log_enabled!(
            target: "frankenterm_gui::native_present_stages",
            log::Level::Debug
        ) {
            self.native_submission_mach_ns()
        } else {
            None
        };
        // Instruments signposts (ft-yccm0.1.5) for the stages it names.
        let signpost = match stage {
            "submit" => procinfo::signpost_interval(procinfo::SignpostName::Commit),
            "present" => procinfo::signpost_interval(procinfo::SignpostName::PresentCallback),
            _ => procinfo::SignpostInterval::inert(),
        };
        let result = work();
        drop(signpost);
        if let Some(begin) = begin {
            if let Some(end) = self.native_submission_mach_ns() {
                log::debug!(
                    target: "frankenterm_gui::native_present_stages",
                    "native_present_stage stage={} begin_mach_ns={} end_mach_ns={} host_duration_ns={}",
                    stage,
                    begin,
                    end,
                    end.saturating_sub(begin),
                );
            }
        }
        result
    }

    pub async fn new(
        window: &Window,
        dimensions: Dimensions,
        config: &ConfigHandle,
    ) -> anyhow::Result<Self> {
        let handle = RawHandlePair::new(window);
        Self::new_impl(handle, dimensions, config).await
    }

    pub async fn new_impl(
        handle: RawHandlePair,
        dimensions: Dimensions,
        config: &ConfigHandle,
    ) -> anyhow::Result<Self> {
        let attempts = backend_attempts(
            config.webgpu_preferred_adapter.is_some(),
            config.webgpu_force_fallback_adapter,
        );
        for (index, attempt) in attempts.iter().copied().enumerate() {
            match Self::new_with_backends(handle, dimensions, config, attempt).await {
                Ok(state) => return Ok(state),
                Err(err) if index + 1 < attempts.len() => {
                    log::warn!(
                        "webgpu on {:?} unavailable: {err:#}; trying {:?}",
                        attempt.backends,
                        attempts[index + 1].backends
                    );
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!("backend_attempts() is never empty")
    }

    async fn new_with_backends(
        handle: RawHandlePair,
        dimensions: Dimensions,
        config: &ConfigHandle,
        attempt: BackendAttempt,
    ) -> anyhow::Result<Self> {
        let backends = attempt.backends;
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = backends;
        let instance = wgpu::Instance::new(descriptor);
        let surface = unsafe {
            instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::from_display_and_window(
                &handle, &handle,
            )?)?
        };

        let mut adapter: Option<wgpu::Adapter> = None;

        if let Some(preference) = &config.webgpu_preferred_adapter {
            for a in instance.enumerate_adapters(backends).await {
                if !a.is_surface_supported(&surface) {
                    let info = adapter_info_to_gpu_info(a.get_info());
                    log::warn!("{} is not compatible with surface", info.to_string());
                    continue;
                }

                let info = a.get_info();

                if preference.name != info.name {
                    continue;
                }

                if preference.device_type != format!("{:?}", info.device_type) {
                    continue;
                }

                if preference.backend != format!("{:?}", info.backend) {
                    continue;
                }

                if let Some(driver) = &preference.driver {
                    if *driver != info.driver {
                        continue;
                    }
                }
                if let Some(vendor) = &preference.vendor {
                    if *vendor != info.vendor {
                        continue;
                    }
                }
                if let Some(device) = &preference.device {
                    if *device != info.device {
                        continue;
                    }
                }

                adapter.replace(a);
                break;
            }

            if adapter.is_none() {
                let adapters = compute_compatibility_list(&instance, backends, &surface).await;
                log::warn!(
                    "Your webgpu preferred adapter '{}' was either not \
                     found or is not compatible with your display. Available:\n{}",
                    preference.to_string(),
                    adapters.join("\n")
                );
            }
        }

        if adapter.is_none() {
            adapter = Some(
                instance
                    .request_adapter(&wgpu::RequestAdapterOptions {
                        power_preference: match config.webgpu_power_preference {
                            WebGpuPowerPreference::HighPerformance => {
                                wgpu::PowerPreference::HighPerformance
                            }
                            WebGpuPowerPreference::LowPower => wgpu::PowerPreference::LowPower,
                        },
                        compatible_surface: Some(&surface),
                        force_fallback_adapter: config.webgpu_force_fallback_adapter,
                        apply_limit_buckets: false,
                    })
                    .await?,
            );
        }

        let adapter = match adapter {
            Some(adapter) => adapter,
            None => {
                let adapters = compute_compatibility_list(&instance, backends, &surface).await;
                return Err(anyhow!(
                    "no compatible adapter found. Available:\n{}",
                    adapters.join("\n")
                ));
            }
        };

        let adapter_info = adapter.get_info();
        log::trace!("Using adapter: {adapter_info:?}");
        if attempt.hardware_only && adapter_info.device_type == wgpu::DeviceType::Cpu {
            return Err(anyhow!(
                "{backends:?} offers only the software adapter {}",
                adapter_info.name
            ));
        }
        let pipeline_cache_probe = build_webgpu_pipeline_cache_probe(&adapter_info, 0);
        let sparse_atlas_probe = build_sparse_atlas_startup_probe(
            &adapter_info,
            &adapter.limits(),
            SparseOverride::Auto,
        );
        log::info!(
            "webgpu pipeline cache probe: key={:016x} file={} arch={} wgpu={} driver={}",
            pipeline_cache_probe.cache_key,
            pipeline_cache_probe.cache_filename,
            pipeline_cache_probe.arch_label,
            pipeline_cache_probe.wgpu_version_label,
            pipeline_cache_probe.driver_label,
        );
        log::info!(
            "webgpu sparse atlas probe: vendor={:?} sparse={} texture_array={} max_layers={} \
             max_texture_2d={} override={} decision={:?} reason={:?}",
            sparse_atlas_probe.vendor,
            sparse_atlas_probe.query.sparse_residency_available,
            sparse_atlas_probe.query.texture_array_available,
            sparse_atlas_probe.query.max_array_layers,
            sparse_atlas_probe.query.max_texture_2d_dim,
            sparse_atlas_probe.override_,
            sparse_atlas_probe.decision.decision,
            sparse_atlas_probe.decision.reason,
        );
        if matches!(
            sparse_atlas_probe.decision.decision,
            SparseDecision::Fallback
        ) {
            log::debug!("webgpu sparse atlas inactive; using flat 2D glyph atlas");
        }
        let caps = surface.get_capabilities(&adapter);
        log::trace!("caps: {caps:?}");
        let downlevel_caps = adapter.get_downlevel_capabilities();
        log::trace!("downlevel_caps: {downlevel_caps:?}");

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                required_features: wgpu::Features::empty(),
                // WebGL doesn't support all of wgpu's features, so if
                // we're building for the web we'll have to disable some.
                required_limits: if cfg!(target_arch = "wasm32") {
                    wgpu::Limits::downlevel_webgl2_defaults()
                } else {
                    wgpu::Limits::downlevel_defaults()
                }
                .using_resolution(adapter.limits()),
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                label: None,
                default_queue: Default::default(),
                memory_hints: Default::default(),
                trace: wgpu::Trace::Off,
            })
            .await?;

        let queue = Arc::new(queue);

        let format = select_surface_format(&caps.formats)?;
        // Need to check that this is supported, as trying to set
        // view_formats without it will cause surface.configure
        // to panic
        // <https://github.com/wezterm/wezterm/issues/3565>
        let view_formats = select_surface_view_formats(format, &downlevel_caps);
        let (surface_width, surface_height) = initial_surface_extent(dimensions);
        let opaque_content = config.window_content_is_opaque();
        let alpha_mode = select_composite_alpha_mode(&caps.alpha_modes, opaque_content);

        // ft-mpc9b.10.3: log the chosen surface's color space at
        // startup. Until the per-display ICC integration beads land,
        // wide-gamut formats are reported with `wide_gamut_unverified`
        // so consumers know the gamut is the modal expected value
        // rather than a measured one.
        let gamut = classify_surface_color_space(format);
        // Compare latency/throughput on one exact native binary. wgpu maps
        // this hint to Metal's drawable count; one can reduce queueing but
        // also removes CPU/GPU overlap. Keep the established default until
        // foreground presentation measurements qualify a different policy.
        let desired_maximum_frame_latency =
            match std::env::var_os("FT_PROFILE_WEBGPU_FRAME_LATENCY") {
                None => 2,
                Some(value) if value == "1" => 1,
                Some(value) if value == "2" => 2,
                Some(value) if value == "3" => 3,
                Some(_) => {
                    log::warn!("FT_PROFILE_WEBGPU_FRAME_LATENCY must be 1, 2 or 3; using 2");
                    2
                }
            };
        log::info!(
            "webgpu surface configured: format={format:?} \
             color_space={:?} wide_gamut_unverified={} hdr_capable={} frame_latency={} \
             alpha_mode={alpha_mode:?}",
            gamut.color_space,
            gamut.wide_gamut_unverified,
            gamut.hdr_capable,
            desired_maximum_frame_latency,
        );

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: surface_width,
            height: surface_height,
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode,
            view_formats,
            desired_maximum_frame_latency,
        };
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::include_wgsl!("../shader.wgsl"));

        let shader_uniform_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                }],
                label: Some("ShaderUniform bind group layout"),
            });
        let shader_uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("ShaderUniform Buffer"),
            contents: bytemuck::bytes_of(&ShaderUniform::default()),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let shader_uniform_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            layout: &shader_uniform_bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: shader_uniform_buffer.as_entire_binding(),
            }],
            label: Some("ShaderUniform Bind Group"),
        });

        let texture_nearest_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let texture_linear_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });

        let texture_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            multisampled: false,
                            view_dimension: wgpu::TextureViewDimension::D2,
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
                label: Some("texture bind group layout"),
            });

        let render_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Render Pipeline Layout"),
                bind_group_layouts: &[
                    Some(&shader_uniform_bind_group_layout),
                    Some(&texture_bind_group_layout),
                    Some(&texture_bind_group_layout),
                ],
                immediate_size: 0,
            });

        let render_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Render Pipeline"),
            layout: Some(&render_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[Some(Vertex::desc())],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),

            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: 1,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            multiview_mask: None,
            cache: None,
        });

        let glyph_quad_instance_render_pipeline =
            moonshot_instanced_glyph_quads_enabled().then(|| {
                let glyph_quad_instance_buffer_layouts =
                    glyph_quad_instance_buffer_layouts().map(Some);
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("Instanced Glyph Quad Render Pipeline"),
                    layout: Some(&render_pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: Some("vs_instanced_glyph_main"),
                        buffers: &glyph_quad_instance_buffer_layouts,
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point: Some("fs_main"),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: config.format,
                            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleStrip,
                        strip_index_format: None,
                        front_face: wgpu::FrontFace::Ccw,
                        cull_mode: None,
                        polygon_mode: wgpu::PolygonMode::Fill,
                        unclipped_depth: false,
                        conservative: false,
                    },
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState {
                        count: 1,
                        mask: !0,
                        alpha_to_coverage_enabled: false,
                    },
                    multiview_mask: None,
                    cache: None,
                })
            });

        Ok(Self {
            adapter_info,
            downlevel_caps,
            instance,
            adapter,
            surface: RefCell::new(surface),
            device,
            queue,
            drawable_ledger: RefCell::new(ledger_configured_drawables(&config)),
            config: RefCell::new(config),
            dimensions: RefCell::new(dimensions),
            render_pipeline,
            glyph_quad_instance_render_pipeline,
            _shader_uniform_ledger: GpuResourceLedger::global()
                .track_buffer(GpuBufferPurpose::Uniform, shader_uniform_buffer.size()),
            shader_uniform_buffer,
            shader_uniform_bind_group,
            handle,
            shader_uniform_bind_group_layout,
            texture_bind_group_layout,
            texture_nearest_sampler,
            texture_linear_sampler,
            needs_force_configure: Cell::new(false),
            surface_alpha_modes: RefCell::new(caps.alpha_modes),
            opaque_content: Cell::new(opaque_content),
            parked: Cell::new(false),
        })
    }

    /// Hold a hidden window's surface at [`PARKED_EXTENT`], so the layer
    /// drops its window-size drawables (ft-34at5: ~240 MB per 6K window),
    /// and take no frame until [`Self::unpark_surface`]. Call it only
    /// between frames. Returns whether the surface was not parked already.
    pub(crate) fn park_surface(&self) -> bool {
        if self.parked.replace(true) {
            return false;
        }
        let dims = *self.dimensions.borrow();
        if let Err(err) = self.configure_surface(dims, false) {
            log::warn!("failed to park webgpu surface: {err:#}");
        }
        true
    }

    /// Let a parked surface take frames again; the configure before the next
    /// acquisition restores the window's extent. Returns whether it was
    /// parked.
    pub(crate) fn unpark_surface(&self) -> bool {
        self.parked.replace(false)
    }

    /// Record whether the window draws only opaque pixels. A change takes
    /// effect at the next surface configure, which `prepare_surface` performs
    /// before the next frame is acquired.
    pub(crate) fn set_opaque_content(&self, opaque: bool) {
        self.opaque_content.set(opaque);
    }

    fn desired_alpha_mode(&self) -> wgpu::CompositeAlphaMode {
        select_composite_alpha_mode(
            &self.surface_alpha_modes.borrow(),
            self.opaque_content.get(),
        )
    }

    /// Re-account the swapchain drawables after a configure applied `config`.
    fn record_configured_surface(&self, config: wgpu::SurfaceConfiguration) {
        // Register the new drawables before releasing the old ones so the
        // ledger's peak reflects the overlap a reconfigure can cause.
        let drawables = ledger_configured_drawables(&config);
        *self.config.borrow_mut() = config;
        *self.drawable_ledger.borrow_mut() = drawables;
    }

    pub fn update_uniform(&self, uniform: ShaderUniform) {
        self.queue
            .write_buffer(&self.shader_uniform_buffer, 0, bytemuck::bytes_of(&uniform));
    }

    pub fn create_glyph_quad_instance_buffers(
        &self,
        buffers: GlyphQuadSoaBuffers<'_>,
    ) -> Option<WebGpuGlyphQuadInstanceBuffers> {
        if buffers.is_empty() {
            return None;
        }

        buffers.assert_consistent_lengths();
        let instance_count = u32::try_from(buffers.len()).expect("glyph instance count fits u32");

        Some(WebGpuGlyphQuadInstanceBuffers {
            positions: self.create_glyph_quad_instance_buffer(
                "Glyph Quad Instance Positions",
                buffers.positions,
            ),
            tex_rects: self.create_glyph_quad_instance_buffer(
                "Glyph Quad Instance Texture Rects",
                buffers.tex_rects,
            ),
            fg_colors: self.create_glyph_quad_instance_buffer(
                "Glyph Quad Instance FG Colors",
                buffers.fg_colors,
            ),
            alt_colors: self.create_glyph_quad_instance_buffer(
                "Glyph Quad Instance Alt Colors",
                buffers.alt_colors,
            ),
            hsv: self.create_glyph_quad_instance_buffer("Glyph Quad Instance HSV", buffers.hsv),
            has_color: self.create_glyph_quad_instance_buffer(
                "Glyph Quad Instance Has Color",
                buffers.has_color,
            ),
            mix_values: self.create_glyph_quad_instance_buffer(
                "Glyph Quad Instance Mix Values",
                buffers.mix_values,
            ),
            instance_count,
        })
    }

    fn create_glyph_quad_instance_buffer<T: bytemuck::Pod>(
        &self,
        label: &'static str,
        values: &[T],
    ) -> wgpu::Buffer {
        self.device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(label),
                usage: wgpu::BufferUsages::VERTEX,
                contents: bytemuck::cast_slice(values),
            })
    }

    pub fn shader_uniform_bind_group(&self) -> &wgpu::BindGroup {
        &self.shader_uniform_bind_group
    }

    #[allow(unused_mut)]
    fn effective_surface_dimensions(&self, mut dims: Dimensions) -> Dimensions {
        // During a live resize on Windows, the Dimensions that we're processing may be
        // lagging behind the true client size. We have to take the very latest value
        // from the window or else the underlying driver will raise an error about
        // the mismatch, so we need to sneakily read through the handle
        match self.handle.window {
            #[cfg(windows)]
            RawWindowHandle::Win32(h) => {
                let mut rect = unsafe { std::mem::zeroed() };
                unsafe { winapi::um::winuser::GetClientRect(h.hwnd.get() as _, &mut rect) };
                dims.pixel_width = (rect.right - rect.left) as usize;
                dims.pixel_height = (rect.bottom - rect.top) as usize;
            }
            _ => {}
        }
        dims
    }

    fn configure_surface(
        &self,
        dims: Dimensions,
        force: bool,
    ) -> anyhow::Result<SurfaceConfigureOutcome> {
        let dims = self.effective_surface_dimensions(dims);
        let previous_requested = *self.dimensions.borrow();
        *self.dimensions.borrow_mut() = dims;
        let (width, height) = if self.parked.get() {
            PARKED_EXTENT
        } else {
            resize_surface_extent(dims)
        };
        if width == 0 || height == 0 {
            // Preserve the last valid applied configuration.  Mutating it to
            // zero would make our model disagree with wgpu, which rejects a
            // zero-sized configure call.
            return Ok(SurfaceConfigureOutcome::DeferredZeroExtent);
        }

        let current = self.config.borrow().clone();
        let alpha_mode = self.desired_alpha_mode();
        if !should_configure_surface(
            resize_surface_extent(previous_requested),
            (current.width, current.height),
            (width, height),
            force || current.alpha_mode != alpha_mode,
        ) {
            return Ok(SurfaceConfigureOutcome::Ready);
        }

        let mut next = current;
        next.alpha_mode = alpha_mode;
        next.width = width;
        next.height = height;
        {
            let surface = self.surface.borrow();
            surface.configure(&self.device, &next);
        }
        self.record_configured_surface(next);
        self.needs_force_configure.set(false);
        Ok(SurfaceConfigureOutcome::Ready)
    }

    /// Resize only when the applied pixel extent changed. Errors are logged
    /// here because legacy resize notifications have no error return channel;
    /// the acquisition path below repeats the operation with typed handling.
    pub fn resize(&self, dims: Dimensions) {
        // Resize normally configures eagerly, before prepare_surface runs.
        // Timing only prepare_surface would hide this driver work behind a
        // later no-op and misattribute it to input dispatch or text reflow.
        if let Err(err) =
            self.profile_native_stage("resize_configure", || self.configure_surface(dims, false))
        {
            log::warn!("failed to resize webgpu surface: {err:#}");
        }
    }

    /// Prepare the surface before acquisition. A suboptimal prior frame forces
    /// same-size configuration only after that frame has been presented or
    /// discarded.
    pub(crate) fn prepare_surface(
        &self,
        dims: Dimensions,
    ) -> anyhow::Result<SurfaceConfigureOutcome> {
        self.profile_native_stage("configure", || {
            if self.parked.get() {
                // A hidden window takes no frame; unparking reopens it.
                self.configure_surface(dims, false)?;
                return Ok(SurfaceConfigureOutcome::DeferredZeroExtent);
            }
            let outcome = self.configure_surface(dims, false)?;
            if outcome == SurfaceConfigureOutcome::Ready && self.needs_force_configure.get() {
                return self.configure_surface(dims, true);
            }
            Ok(outcome)
        })
    }

    pub(crate) fn force_configure(
        &self,
        dims: Dimensions,
    ) -> anyhow::Result<SurfaceConfigureOutcome> {
        self.configure_surface(dims, true)
    }

    pub(crate) fn recreate_surface(
        &self,
        dims: Dimensions,
    ) -> anyhow::Result<SurfaceConfigureOutcome> {
        let dims = self.effective_surface_dimensions(dims);
        let (width, height) = resize_surface_extent(dims);
        if width == 0 || height == 0 {
            *self.dimensions.borrow_mut() = dims;
            return Ok(SurfaceConfigureOutcome::DeferredZeroExtent);
        }

        let target = unsafe {
            wgpu::SurfaceTargetUnsafe::from_display_and_window(&self.handle, &self.handle)?
        };
        let candidate: wgpu::Surface<'static> =
            unsafe { self.instance.create_surface_unsafe(target)? };
        if !self.adapter.is_surface_supported(&candidate) {
            return Err(anyhow!(
                "replacement surface is incompatible with the active webgpu adapter"
            ));
        }

        let caps = candidate.get_capabilities(&self.adapter);
        let mut next = self.config.borrow().clone();
        if !caps.formats.contains(&next.format) {
            return Err(anyhow!(
                "replacement surface does not support active pipeline format {:?}; renderer rebuild required",
                next.format
            ));
        }
        if !caps.usages.contains(next.usage) {
            return Err(anyhow!(
                "replacement surface does not support active usage {:?}; renderer rebuild required",
                next.usage
            ));
        }
        if !caps.present_modes.contains(&next.present_mode) {
            if caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
                next.present_mode = wgpu::PresentMode::Fifo;
            } else {
                return Err(anyhow!(
                    "replacement surface has no compatible presentation mode"
                ));
            }
        }
        next.alpha_mode = select_composite_alpha_mode(&caps.alpha_modes, self.opaque_content.get());
        next.view_formats = select_surface_view_formats(next.format, &self.downlevel_caps);
        next.width = width;
        next.height = height;

        // Configure the candidate before publishing it. No texture can refer
        // to this fresh surface, so this cannot violate wgpu's live-texture
        // configure precondition.
        candidate.configure(&self.device, &next);
        let old = self.surface.replace(candidate);
        *self.surface_alpha_modes.borrow_mut() = caps.alpha_modes;
        self.record_configured_surface(next);
        *self.dimensions.borrow_mut() = dims;
        self.needs_force_configure.set(false);
        drop(old);
        Ok(SurfaceConfigureOutcome::Ready)
    }

    pub(crate) fn acquire_surface_frame(
        &self,
    ) -> Result<AcquiredWebGpuFrame, WebGpuSurfaceTextureError> {
        let current = self.profile_native_stage("acquire", || {
            let surface = self.surface.borrow();
            surface.get_current_texture()
        });
        match current {
            wgpu::CurrentSurfaceTexture::Success(texture) => Ok(AcquiredWebGpuFrame {
                texture,
                suboptimal: false,
            }),
            wgpu::CurrentSurfaceTexture::Suboptimal(texture) => {
                self.needs_force_configure.set(true);
                Ok(AcquiredWebGpuFrame {
                    texture,
                    suboptimal: true,
                })
            }
            wgpu::CurrentSurfaceTexture::Timeout => Err(WebGpuSurfaceTextureError::Timeout),
            wgpu::CurrentSurfaceTexture::Occluded => Err(WebGpuSurfaceTextureError::Occluded),
            wgpu::CurrentSurfaceTexture::Outdated => Err(WebGpuSurfaceTextureError::Outdated),
            wgpu::CurrentSurfaceTexture::Lost => Err(WebGpuSurfaceTextureError::Lost),
            wgpu::CurrentSurfaceTexture::Validation => Err(WebGpuSurfaceTextureError::Validation),
        }
    }
}

#[cfg(test)]
mod backend_attempt_tests {
    use super::{BackendAttempt, backend_attempts};

    const EVERY: BackendAttempt = BackendAttempt {
        backends: wgpu::Backends::all(),
        hardware_only: false,
    };

    #[test]
    fn windows_tries_direct3d_12_before_every_backend() {
        for preferred in [false, true] {
            for force_fallback in [false, true] {
                let attempts = backend_attempts(preferred, force_fallback);
                // The last search always takes any adapter on any backend.
                assert_eq!(attempts.last(), Some(&EVERY));
                if cfg!(windows) && !preferred && !force_fallback {
                    // Direct3D 12 first, refusing WARP so a GPU that only
                    // another backend lists is still found.
                    let direct3d_12 = BackendAttempt {
                        backends: wgpu::Backends::DX12,
                        hardware_only: true,
                    };
                    assert_eq!(attempts, [direct3d_12, EVERY]);
                } else {
                    assert_eq!(attempts, [EVERY]);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        WEBGPU_PIPELINE_CACHE_WGPU_VERSION_LABEL, WEBGPU_SHADER_SOURCE, WebGpuDirectScanoutInputs,
        WebGpuDisplaySession, WebGpuPresentProbeInputs, WebGpuTearingFreeInputs,
        WebGpuTearingFreeMode, WebGpuTearingFreeReason, build_sparse_atlas_startup_probe,
        build_webgpu_pipeline_cache_probe, classify_sparse_atlas_vendor,
        classify_surface_color_space, copy_padded_readback_to_image, decide_webgpu_direct_scanout,
        decide_webgpu_present_from_probe, decide_webgpu_tearing_free_present,
        initial_surface_extent, padded_readback_bytes_per_row, resize_surface_extent,
        select_composite_alpha_mode, select_surface_format, select_surface_view_formats,
        select_view_formats_for_format, should_configure_surface, wait_for_webgpu_readback_map,
        webgpu_direct_scanout_compositor, webgpu_pipeline_cache_hash, webgpu_vrr_probe_inputs,
    };
    use anyhow::anyhow;
    use frankenterm_core::display_pipeline::{
        PresentAction, ScanoutBlockReason, ScanoutEligibility, VrrMechanism, VrrPlatform,
        WaylandCompositor, X11WindowManager,
    };
    use frankenterm_core::display_platform_probe::{
        DisplayProbeResult, PlatformOs, ProbeConfidence, RecordingProbe, RecordingState,
        RefreshRangeProbe, VrrProbe, VrrSupportLevel,
    };
    use frankenterm_core::sparse_texture_atlas::{
        GpuVendor, SparseDecision, SparseFeatureQuery, SparseOverride,
    };
    use frankenterm_core::wayland_direct_scanout::{
        BufferFormat as DirectScanoutBufferFormat, DirectScanoutDecision,
        ScanoutFallback as DirectScanoutFallback, ScanoutSupport as DirectScanoutSupport,
        WaylandCompositor as DirectScanoutCompositor,
    };
    use std::collections::VecDeque;
    use std::sync::mpsc;

    /// `shader.wgsl` must parse and validate, and the Rust `ShaderUniform`
    /// that fills its uniform buffer must have the WGSL struct's exact
    /// layout: a mismatch shifts every field after it on the GPU.
    #[test]
    fn shader_uniform_matches_the_wgsl_uniform_layout() {
        use super::ShaderUniform;
        use std::mem::{offset_of, size_of};
        use wgpu::naga;

        let module = naga::front::wgsl::parse_str(WEBGPU_SHADER_SOURCE)
            .unwrap_or_else(|err| panic!("shader.wgsl does not parse: {err}"));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .unwrap_or_else(|err| panic!("shader.wgsl does not validate: {err:?}"));

        let (_, uniform) = module
            .types
            .iter()
            .find(|(_, ty)| ty.name.as_deref() == Some("ShaderUniform"))
            .expect("shader.wgsl declares struct ShaderUniform");
        let naga::TypeInner::Struct { members, span } = &uniform.inner else {
            panic!("ShaderUniform is not a struct: {:?}", uniform.inner);
        };
        let wgsl_layout: Vec<(&str, usize)> = members
            .iter()
            .map(|member| {
                (
                    member.name.as_deref().unwrap_or("<unnamed>"),
                    member.offset as usize,
                )
            })
            .collect();
        assert_eq!(
            wgsl_layout,
            vec![
                (
                    "foreground_text_hsb",
                    offset_of!(ShaderUniform, foreground_text_hsb)
                ),
                ("milliseconds", offset_of!(ShaderUniform, milliseconds)),
                ("projection", offset_of!(ShaderUniform, projection)),
                (
                    "text_composition",
                    offset_of!(ShaderUniform, text_composition)
                ),
            ]
        );
        assert_eq!(*span as usize, size_of::<ShaderUniform>());
    }

    /// ft-yccm0.1.7: drawables are accounted as wgpu-hal Metal configures
    /// them: clamp(latency, 1..=3) + 1 images of width x height texels.
    #[test]
    fn configured_drawables_follow_the_metal_frame_latency_rule() {
        use super::ledger_configured_drawables;
        use frankenterm_alloc::resource_ledger::{GpuResourceLedger, GpuTexturePurpose};

        let config = |latency, format| wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: 1600,
            height: 1000,
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
            desired_maximum_frame_latency: latency,
        };
        let live = || {
            GpuResourceLedger::global()
                .texture_counter(GpuTexturePurpose::Drawable)
                .live_count
        };
        let before = live();
        for (latency, expected) in [(0, 2), (1, 2), (2, 3), (3, 4), (9, 4)] {
            let drawables =
                ledger_configured_drawables(&config(latency, wgpu::TextureFormat::Bgra8Unorm));
            assert_eq!(drawables.len(), expected, "latency {latency}");
            assert!(
                drawables
                    .iter()
                    .all(|guard| guard.bytes() == 1600 * 1000 * 4)
            );
        }
        let wide = ledger_configured_drawables(&config(2, wgpu::TextureFormat::Rgba16Float));
        assert!(wide.iter().all(|guard| guard.bytes() == 1600 * 1000 * 8));
        drop(wide);
        assert_eq!(live(), before, "dropped drawables leave the ledger");
    }
    use std::time::{Duration, Instant};
    use window::Dimensions;
    use window::bitmaps::{BitmapImage, Image};

    fn probe(platform: PlatformOs, recording: RecordingState) -> DisplayProbeResult {
        DisplayProbeResult {
            platform,
            refresh: RefreshRangeProbe {
                max_hz: 144,
                min_hz: 48,
                preferred_hz: 120,
                confidence: ProbeConfidence::Authoritative,
            },
            vrr: VrrProbe {
                level: VrrSupportLevel::EnabledAndAvailable,
                confidence: ProbeConfidence::Authoritative,
            },
            recording: RecordingProbe {
                state: recording,
                confidence: ProbeConfidence::Authoritative,
            },
            probe_succeeded: true,
            probe_skipped_reason: None,
        }
    }

    fn present_inputs(
        probe: &DisplayProbeResult,
        session: WebGpuDisplaySession,
    ) -> WebGpuPresentProbeInputs<'_> {
        WebGpuPresentProbeInputs {
            probe,
            session,
            scanout: ScanoutEligibility::Eligible,
            dedup_says_skip: false,
            a11y_query_in_flight: false,
            manual_flush_requested: false,
            post_layout_change: false,
        }
    }

    fn tearing_free_decision(
        present: WebGpuPresentProbeInputs<'_>,
        input_event_age: Option<Duration>,
    ) -> super::WebGpuTearingFreeDecision {
        decide_webgpu_tearing_free_present(WebGpuTearingFreeInputs {
            present,
            input_event_age,
            latency_critical_window: Duration::from_millis(16),
        })
    }

    fn adapter_info(driver: &str, driver_info: &str) -> wgpu::AdapterInfo {
        wgpu::AdapterInfo {
            name: "Test GPU".to_string(),
            vendor: 0x10de,
            device: 0x2684,
            device_type: wgpu::DeviceType::DiscreteGpu,
            device_pci_bus_id: String::new(),
            driver: driver.to_string(),
            driver_info: driver_info.to_string(),
            backend: wgpu::Backend::Vulkan,
            subgroup_min_size: wgpu::MINIMUM_SUBGROUP_MIN_SIZE,
            subgroup_max_size: wgpu::MAXIMUM_SUBGROUP_MAX_SIZE,
            transient_saves_memory: Some(false),
            limit_bucket: None,
        }
    }

    #[allow(dead_code)]
    #[derive(Debug)]
    struct ReadbackWaitSnapshot {
        result: String,
        poll_calls: usize,
        recv_timeouts_ms: Vec<u128>,
    }

    fn snapshot_readback_wait<E: std::fmt::Debug>(
        recv_results: impl IntoIterator<Item = Result<Result<(), E>, mpsc::RecvTimeoutError>>,
        now_offsets_ms: impl IntoIterator<Item = u64>,
    ) -> ReadbackWaitSnapshot {
        let timeout = Duration::from_millis(20);
        let poll_interval = Duration::from_millis(5);
        let base = Instant::now();
        let mut recv_results = recv_results.into_iter().collect::<VecDeque<_>>();
        let mut now_offsets = now_offsets_ms
            .into_iter()
            .map(|offset| base + Duration::from_millis(offset))
            .collect::<VecDeque<_>>();
        let mut last_now = base;
        let mut poll_calls = 0;
        let mut recv_timeouts_ms = Vec::new();
        let result = wait_for_webgpu_readback_map(
            timeout,
            poll_interval,
            || {
                poll_calls += 1;
                Ok(())
            },
            |timeout| {
                recv_timeouts_ms.push(timeout.as_millis());
                recv_results
                    .pop_front()
                    .expect("test must provide enough recv results")
            },
            || {
                let now = now_offsets.pop_front().unwrap_or(last_now);
                last_now = now;
                now
            },
        );

        ReadbackWaitSnapshot {
            result: result
                .map(|_| "ok".to_string())
                .unwrap_or_else(|err| err.to_string()),
            poll_calls,
            recv_timeouts_ms,
        }
    }

    #[test]
    fn webgpu_probe_maps_wayland_session_to_tearing_control() {
        let (platform, compositor, x11_present_available) = webgpu_vrr_probe_inputs(
            PlatformOs::Linux,
            WebGpuDisplaySession::Wayland {
                compositor: Some(WaylandCompositor::Sway),
            },
        );

        assert_eq!(platform, VrrPlatform::Wayland);
        assert_eq!(compositor, Some(WaylandCompositor::Sway));
        assert!(!x11_present_available);
    }

    #[test]
    fn webgpu_probe_maps_x11_session_to_present_extension_flag() {
        let (platform, compositor, x11_present_available) = webgpu_vrr_probe_inputs(
            PlatformOs::Linux,
            WebGpuDisplaySession::X11 {
                window_manager: Some(X11WindowManager::Kwin),
                present_extension_available: true,
            },
        );

        assert_eq!(platform, VrrPlatform::X11);
        assert_eq!(compositor, None);
        assert!(x11_present_available);
    }

    #[test]
    fn webgpu_direct_scanout_maps_known_wayland_compositor() {
        let compositor = webgpu_direct_scanout_compositor(
            PlatformOs::Linux,
            WebGpuDisplaySession::Wayland {
                compositor: Some(WaylandCompositor::Hyprland),
            },
        );

        assert_eq!(compositor, Some(DirectScanoutCompositor::Hyprland));
    }

    #[test]
    fn webgpu_direct_scanout_activates_when_wayland_gates_pass() {
        let probe = probe(PlatformOs::Linux, RecordingState::Inactive);
        let decision = decide_webgpu_direct_scanout(WebGpuDirectScanoutInputs {
            probe: &probe,
            session: WebGpuDisplaySession::Wayland {
                compositor: Some(WaylandCompositor::Sway),
            },
            support: DirectScanoutSupport::Native,
            fullscreen: true,
            cursor_overlay_required: false,
            partial_occlusion: false,
            driver_known_broken: false,
            compositor_advertised: &[
                DirectScanoutBufferFormat::Rgba8,
                DirectScanoutBufferFormat::Bgra8,
            ],
        });

        assert_eq!(
            decision.direct_scanout,
            DirectScanoutDecision::Active {
                format: DirectScanoutBufferFormat::Bgra8
            }
        );
        assert_eq!(decision.present_scanout, ScanoutEligibility::Eligible);
        assert!(decision.should_submit_dmabuf());
    }

    #[test]
    fn webgpu_direct_scanout_blocks_dmabuf_when_recording_probe_is_unknown() {
        let probe = probe(PlatformOs::Linux, RecordingState::UnknownAssumeActive);
        let decision = decide_webgpu_direct_scanout(WebGpuDirectScanoutInputs {
            probe: &probe,
            session: WebGpuDisplaySession::Wayland {
                compositor: Some(WaylandCompositor::Mutter),
            },
            support: DirectScanoutSupport::Native,
            fullscreen: true,
            cursor_overlay_required: false,
            partial_occlusion: false,
            driver_known_broken: false,
            compositor_advertised: &[DirectScanoutBufferFormat::Bgra8],
        });

        assert!(matches!(
            decision.direct_scanout,
            DirectScanoutDecision::Active { .. }
        ));
        assert_eq!(
            decision.present_scanout.block_reason(),
            Some(ScanoutBlockReason::RecordingActive)
        );
        assert!(!decision.should_submit_dmabuf());
    }

    #[test]
    fn webgpu_direct_scanout_maps_x11_to_compositor_fallback() {
        let probe = probe(PlatformOs::Linux, RecordingState::Inactive);
        let decision = decide_webgpu_direct_scanout(WebGpuDirectScanoutInputs {
            probe: &probe,
            session: WebGpuDisplaySession::X11 {
                window_manager: Some(X11WindowManager::I3),
                present_extension_available: true,
            },
            support: DirectScanoutSupport::Native,
            fullscreen: true,
            cursor_overlay_required: false,
            partial_occlusion: false,
            driver_known_broken: false,
            compositor_advertised: &[DirectScanoutBufferFormat::Bgra8],
        });

        assert_eq!(
            decision.direct_scanout,
            DirectScanoutDecision::Fallback {
                cause: DirectScanoutFallback::CompositorUnsupported
            }
        );
        assert_eq!(
            decision.present_scanout.block_reason(),
            Some(ScanoutBlockReason::CompositorNoDmabuf)
        );
        assert!(!decision.should_submit_dmabuf());
    }

    #[test]
    fn webgpu_direct_scanout_maps_cursor_overlay_to_present_overlay_block() {
        let probe = probe(PlatformOs::Linux, RecordingState::Inactive);
        let decision = decide_webgpu_direct_scanout(WebGpuDirectScanoutInputs {
            probe: &probe,
            session: WebGpuDisplaySession::Wayland {
                compositor: Some(WaylandCompositor::Kwin),
            },
            support: DirectScanoutSupport::Native,
            fullscreen: true,
            cursor_overlay_required: true,
            partial_occlusion: false,
            driver_known_broken: false,
            compositor_advertised: &[DirectScanoutBufferFormat::Bgra8],
        });

        assert_eq!(
            decision.direct_scanout,
            DirectScanoutDecision::Fallback {
                cause: DirectScanoutFallback::CursorOverlay
            }
        );
        assert_eq!(
            decision.present_scanout.block_reason(),
            Some(ScanoutBlockReason::MultiPaneOverlayPresent)
        );
        assert!(!decision.should_submit_dmabuf());
    }

    #[test]
    fn webgpu_pipeline_cache_probe_uses_adapter_driver_and_shader_hash() {
        let adapter = adapter_info("nvidia", "535.154.05");
        let probe = build_webgpu_pipeline_cache_probe(&adapter, 0xfeed_cafe);

        assert_eq!(
            probe.wgpu_version_label,
            WEBGPU_PIPELINE_CACHE_WGPU_VERSION_LABEL
        );
        assert_eq!(
            probe.version.wgpu_version_hash,
            webgpu_pipeline_cache_hash(WEBGPU_PIPELINE_CACHE_WGPU_VERSION_LABEL)
        );
        assert_eq!(
            probe.version.shader_hash,
            webgpu_pipeline_cache_hash(WEBGPU_SHADER_SOURCE)
        );
        assert_eq!(probe.version.ft_binary_hash, 0xfeed_cafe);
        assert!(probe.driver_label.contains("nvidia"));
        assert!(probe.driver_label.contains("535.154.05"));
        assert!(probe.cache_filename.ends_with("-wgpu-30.0.1.bin"));
    }

    #[test]
    fn webgpu_pipeline_cache_version_matches_selected_dependency() {
        let version = WEBGPU_PIPELINE_CACHE_WGPU_VERSION_LABEL
            .strip_prefix("wgpu-")
            .expect("pipeline cache version names its dependency");
        let manifest = include_str!("../../../../Cargo.toml");
        let declaration = format!("wgpu = {version:?}");
        assert!(
            manifest.lines().any(|line| line.trim() == declaration),
            "update the diagnostic identity when the workspace WGPU version changes"
        );
        let lockfile = include_str!("../../../../Cargo.lock");
        let selected_versions: Vec<_> = lockfile
            .split("[[package]]")
            .filter(|package| package.lines().any(|line| line == "name = \"wgpu\""))
            .flat_map(|package| {
                package
                    .lines()
                    .filter_map(|line| line.strip_prefix("version = "))
            })
            .collect();
        assert_eq!(selected_versions, vec![format!("{version:?}")]);
    }

    #[test]
    fn webgpu_pipeline_cache_probe_changes_when_driver_changes() {
        let old = build_webgpu_pipeline_cache_probe(&adapter_info("nvidia", "535.154.05"), 7);
        let new = build_webgpu_pipeline_cache_probe(&adapter_info("nvidia", "550.40.07"), 7);

        assert_ne!(
            old.version.driver_version_hash,
            new.version.driver_version_hash
        );
        assert_ne!(old.cache_key, new.cache_key);
    }

    #[test]
    fn webgpu_pipeline_cache_probe_uses_unknown_driver_fallback_label() {
        let probe = build_webgpu_pipeline_cache_probe(&adapter_info("", ""), 1);

        assert!(probe.driver_label.contains("unknown|unknown"));
        assert_ne!(probe.version.driver_version_hash, 0);
    }

    #[test]
    fn sparse_atlas_vendor_classifies_tier_one_pci_ids() {
        let mut nvidia = adapter_info("nvidia", "535.154.05");
        nvidia.vendor = 0x10de;
        assert_eq!(classify_sparse_atlas_vendor(&nvidia), GpuVendor::Nvidia);

        let mut amd = adapter_info("amd", "mesa radv");
        amd.vendor = 0x1002;
        assert_eq!(classify_sparse_atlas_vendor(&amd), GpuVendor::AmdGcn1Plus);

        let mut apple = adapter_info("metal", "apple");
        apple.vendor = 0x106b;
        assert_eq!(
            classify_sparse_atlas_vendor(&apple),
            GpuVendor::AppleSilicon
        );
    }

    #[test]
    fn sparse_atlas_vendor_splits_intel_generation_by_adapter_name() {
        let mut tiger_lake = adapter_info("mesa", "iris");
        tiger_lake.vendor = 0x8086;
        tiger_lake.name = "Intel Iris Xe Graphics".to_string();
        assert_eq!(
            classify_sparse_atlas_vendor(&tiger_lake),
            GpuVendor::IntelTigerLakePlus
        );

        let mut older = adapter_info("mesa", "i965");
        older.vendor = 0x8086;
        older.name = "Intel HD Graphics 4000".to_string();
        assert_eq!(classify_sparse_atlas_vendor(&older), GpuVendor::IntelOlder);
    }

    #[test]
    fn sparse_atlas_startup_probe_uses_flat_fallback_until_wgpu_exposes_sparse_residency() {
        let adapter = adapter_info("nvidia", "535.154.05");
        let limits = wgpu::Limits {
            max_texture_array_layers: 128,
            max_texture_dimension_2d: 8192,
            ..wgpu::Limits::downlevel_defaults()
        };
        let probe = build_sparse_atlas_startup_probe(&adapter, &limits, SparseOverride::Auto);

        assert_eq!(probe.vendor, GpuVendor::Nvidia);
        assert_eq!(
            probe.query,
            SparseFeatureQuery {
                sparse_residency_available: false,
                texture_array_available: true,
                max_array_layers: 128,
                max_texture_2d_dim: 8192,
            }
        );
        assert_eq!(probe.decision.decision, SparseDecision::Fallback);
        assert_eq!(
            probe.decision.reason,
            frankenterm_core::sparse_texture_atlas::SparseDecisionReason::FeatureQueryNegative
        );
    }

    #[test]
    fn sparse_atlas_startup_probe_honors_force_on_override() {
        let adapter = adapter_info("nvidia", "535.154.05");
        let probe = build_sparse_atlas_startup_probe(
            &adapter,
            &wgpu::Limits::downlevel_defaults(),
            SparseOverride::ForceOn,
        );

        assert_eq!(probe.decision.decision, SparseDecision::Native);
        assert_eq!(
            probe.decision.reason,
            frankenterm_core::sparse_texture_atlas::SparseDecisionReason::Override
        );
    }

    #[test]
    fn webgpu_present_probe_forces_present_when_recording_probe_is_unknown() {
        let probe = probe(PlatformOs::MacOs, RecordingState::UnknownAssumeActive);
        let action = decide_webgpu_present_from_probe(WebGpuPresentProbeInputs {
            probe: &probe,
            session: WebGpuDisplaySession::Native,
            scanout: ScanoutEligibility::Blocked(ScanoutBlockReason::NotFullscreen),
            dedup_says_skip: true,
            a11y_query_in_flight: false,
            manual_flush_requested: false,
            post_layout_change: false,
        });

        match action {
            PresentAction::ForcePresent { mechanism, reason } => {
                assert_eq!(mechanism, VrrMechanism::CaDisplayLinkDynamic);
                assert_eq!(
                    reason,
                    frankenterm_core::display_pipeline::ForcePresentReason::ScreenRecordingActive
                );
            }
            other => panic!("expected ForcePresent, got {other:?}"),
        }
    }

    #[test]
    fn webgpu_present_probe_allows_dedup_skip_when_recording_inactive() {
        let probe = probe(PlatformOs::Linux, RecordingState::Inactive);
        let action = decide_webgpu_present_from_probe(WebGpuPresentProbeInputs {
            probe: &probe,
            session: WebGpuDisplaySession::Wayland {
                compositor: Some(WaylandCompositor::Mutter),
            },
            scanout: ScanoutEligibility::Eligible,
            dedup_says_skip: true,
            a11y_query_in_flight: false,
            manual_flush_requested: false,
            post_layout_change: false,
        });

        assert_eq!(action, PresentAction::Skip);
    }

    #[test]
    fn webgpu_present_probe_presents_with_x11_mechanism_when_dedup_keeps_frame() {
        let probe = probe(PlatformOs::Linux, RecordingState::Inactive);
        let action = decide_webgpu_present_from_probe(WebGpuPresentProbeInputs {
            probe: &probe,
            session: WebGpuDisplaySession::X11 {
                window_manager: Some(X11WindowManager::I3),
                present_extension_available: true,
            },
            scanout: ScanoutEligibility::Blocked(ScanoutBlockReason::NotFullscreen),
            dedup_says_skip: false,
            a11y_query_in_flight: false,
            manual_flush_requested: false,
            post_layout_change: false,
        });

        match action {
            PresentAction::PresentNow { mechanism, scanout } => {
                assert_eq!(mechanism, VrrMechanism::XPresentAsync);
                assert_eq!(
                    scanout.block_reason(),
                    Some(ScanoutBlockReason::NotFullscreen)
                );
            }
            other => panic!("expected PresentNow, got {other:?}"),
        }
    }

    #[test]
    fn tearing_free_present_uses_wayland_immediate_for_recent_input() {
        let probe = probe(PlatformOs::Linux, RecordingState::Inactive);
        let decision = tearing_free_decision(
            present_inputs(
                &probe,
                WebGpuDisplaySession::Wayland {
                    compositor: Some(WaylandCompositor::Sway),
                },
            ),
            Some(Duration::from_millis(4)),
        );

        assert!(decision.uses_immediate_present());
        assert_eq!(
            decision.mode,
            WebGpuTearingFreeMode::ImmediateTearingAllowed
        );
        assert_eq!(
            decision.reason,
            WebGpuTearingFreeReason::InputLatencyCritical
        );
        assert!(matches!(
            decision.action,
            PresentAction::PresentNow {
                mechanism: VrrMechanism::WpTearingControlV1,
                ..
            }
        ));
    }

    #[test]
    fn tearing_free_present_keeps_vsync_when_input_is_stale() {
        let probe = probe(PlatformOs::Linux, RecordingState::Inactive);
        let decision = tearing_free_decision(
            present_inputs(
                &probe,
                WebGpuDisplaySession::Wayland {
                    compositor: Some(WaylandCompositor::Sway),
                },
            ),
            Some(Duration::from_millis(17)),
        );

        assert!(!decision.uses_immediate_present());
        assert_eq!(decision.mode, WebGpuTearingFreeMode::Vsync);
        assert_eq!(decision.reason, WebGpuTearingFreeReason::NoRecentInput);
    }

    #[test]
    fn tearing_free_present_uses_xpresent_immediate_for_recent_input() {
        let probe = probe(PlatformOs::Linux, RecordingState::Inactive);
        let decision = tearing_free_decision(
            present_inputs(
                &probe,
                WebGpuDisplaySession::X11 {
                    window_manager: Some(X11WindowManager::Kwin),
                    present_extension_available: true,
                },
            ),
            Some(Duration::from_millis(1)),
        );

        assert!(decision.uses_immediate_present());
        assert_eq!(
            decision.reason,
            WebGpuTearingFreeReason::InputLatencyCritical
        );
        assert!(matches!(
            decision.action,
            PresentAction::PresentNow {
                mechanism: VrrMechanism::XPresentAsync,
                ..
            }
        ));
    }

    #[test]
    fn tearing_free_present_keeps_vsync_when_xpresent_is_missing() {
        let probe = probe(PlatformOs::Linux, RecordingState::Inactive);
        let decision = tearing_free_decision(
            present_inputs(
                &probe,
                WebGpuDisplaySession::X11 {
                    window_manager: Some(X11WindowManager::Kwin),
                    present_extension_available: false,
                },
            ),
            Some(Duration::from_millis(1)),
        );

        assert!(!decision.uses_immediate_present());
        assert_eq!(decision.mode, WebGpuTearingFreeMode::Vsync);
        assert_eq!(decision.reason, WebGpuTearingFreeReason::XPresentMissing);
        assert!(matches!(
            decision.action,
            PresentAction::PresentNow {
                mechanism: VrrMechanism::FixedRate,
                ..
            }
        ));
    }

    #[test]
    fn tearing_free_present_keeps_macos_on_vsync() {
        let probe = probe(PlatformOs::MacOs, RecordingState::Inactive);
        let decision = tearing_free_decision(
            present_inputs(&probe, WebGpuDisplaySession::Native),
            Some(Duration::from_millis(1)),
        );

        assert!(!decision.uses_immediate_present());
        assert_eq!(decision.mode, WebGpuTearingFreeMode::Vsync);
        assert_eq!(decision.reason, WebGpuTearingFreeReason::MacOsAlwaysVsync);
        assert!(matches!(
            decision.action,
            PresentAction::PresentNow {
                mechanism: VrrMechanism::CaDisplayLinkDynamic,
                ..
            }
        ));
    }

    #[test]
    fn tearing_free_present_keeps_forced_present_on_vsync() {
        let probe = probe(PlatformOs::Linux, RecordingState::Inactive);
        let mut present = present_inputs(
            &probe,
            WebGpuDisplaySession::Wayland {
                compositor: Some(WaylandCompositor::Sway),
            },
        );
        present.manual_flush_requested = true;
        let decision = tearing_free_decision(present, Some(Duration::from_millis(1)));

        assert!(!decision.uses_immediate_present());
        assert_eq!(decision.mode, WebGpuTearingFreeMode::Vsync);
        assert_eq!(decision.reason, WebGpuTearingFreeReason::ForcedPresent);
        assert!(matches!(
            decision.action,
            PresentAction::ForcePresent { .. }
        ));
    }

    #[test]
    fn tearing_free_present_keeps_dedup_skip_on_vsync() {
        let probe = probe(PlatformOs::Linux, RecordingState::Inactive);
        let mut present = present_inputs(
            &probe,
            WebGpuDisplaySession::Wayland {
                compositor: Some(WaylandCompositor::Sway),
            },
        );
        present.dedup_says_skip = true;
        let decision = tearing_free_decision(present, Some(Duration::from_millis(1)));

        assert!(!decision.uses_immediate_present());
        assert_eq!(decision.mode, WebGpuTearingFreeMode::Vsync);
        assert_eq!(decision.reason, WebGpuTearingFreeReason::DedupSkipped);
        assert_eq!(decision.action, PresentAction::Skip);
    }

    #[test]
    fn surface_format_prefers_srgb_variant() {
        let formats = [
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureFormat::Bgra8UnormSrgb,
        ];

        assert_eq!(
            select_surface_format(&formats).unwrap(),
            wgpu::TextureFormat::Bgra8UnormSrgb
        );
    }

    #[test]
    fn surface_format_uses_first_when_no_srgb_variant_exists() {
        let formats = [
            wgpu::TextureFormat::Rgba16Float,
            wgpu::TextureFormat::Bgra8Unorm,
        ];

        assert_eq!(
            select_surface_format(&formats).unwrap(),
            wgpu::TextureFormat::Rgba16Float
        );
    }

    #[test]
    fn surface_format_keeps_first_family_even_if_later_entries_have_srgb_pairs() {
        let formats = [
            wgpu::TextureFormat::Rgba16Float,
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureFormat::Bgra8UnormSrgb,
        ];

        assert_eq!(
            select_surface_format(&formats).unwrap(),
            wgpu::TextureFormat::Rgba16Float
        );
    }

    #[test]
    fn surface_format_rejects_empty_capabilities_list() {
        assert!(select_surface_format(&[]).is_err());
    }

    /// ft-mpc9b.10.3: the surface-format classifier picks the right
    /// `ColorSpace` for the formats `select_surface_format` actually
    /// chooses. Locks in the bridge between `wgpu::TextureFormat`'s
    /// `Debug` name and `frankenterm_core::color_management::SurfaceFormatGamut`.
    #[test]
    fn surface_color_space_classifier_recognizes_srgb_path() {
        use frankenterm_core::color_management::ColorSpace;
        let cls = classify_surface_color_space(wgpu::TextureFormat::Bgra8UnormSrgb);
        assert_eq!(cls.color_space, ColorSpace::Srgb);
        assert!(!cls.wide_gamut_unverified);
        assert!(!cls.hdr_capable);
    }

    #[test]
    fn surface_color_space_classifier_flags_wide_gamut_as_unverified() {
        use frankenterm_core::color_management::ColorSpace;
        let cls = classify_surface_color_space(wgpu::TextureFormat::Rgba16Float);
        assert_eq!(cls.color_space, ColorSpace::DisplayP3);
        assert!(cls.wide_gamut_unverified);
        assert!(cls.hdr_capable);
    }

    #[test]
    fn surface_color_space_classifier_handles_unknown_formats() {
        use frankenterm_core::color_management::ColorSpace;
        let cls = classify_surface_color_space(wgpu::TextureFormat::R8Sint);
        assert_eq!(cls.color_space, ColorSpace::Unknown);
    }

    #[test]
    fn surface_view_formats_require_support_flag() {
        let mut caps = wgpu::DownlevelCapabilities::default();
        let format = wgpu::TextureFormat::Bgra8UnormSrgb;

        caps.flags
            .remove(wgpu::DownlevelFlags::SURFACE_VIEW_FORMATS);
        assert!(select_surface_view_formats(format, &caps).is_empty());

        caps.flags
            .insert(wgpu::DownlevelFlags::SURFACE_VIEW_FORMATS);
        assert_eq!(
            select_surface_view_formats(format, &caps),
            vec![
                wgpu::TextureFormat::Bgra8UnormSrgb,
                wgpu::TextureFormat::Bgra8Unorm,
            ]
        );
    }

    #[test]
    fn view_formats_deduplicate_when_format_has_no_srgb_pair() {
        assert_eq!(
            select_view_formats_for_format(wgpu::TextureFormat::Rgba16Float),
            vec![wgpu::TextureFormat::Rgba16Float]
        );
    }

    #[test]
    fn view_formats_normalize_linear_input_to_srgb_then_linear() {
        assert_eq!(
            select_view_formats_for_format(wgpu::TextureFormat::Bgra8Unorm),
            vec![
                wgpu::TextureFormat::Bgra8UnormSrgb,
                wgpu::TextureFormat::Bgra8Unorm,
            ]
        );
    }

    #[test]
    fn view_formats_normalize_srgb_input_to_srgb_then_linear() {
        assert_eq!(
            select_view_formats_for_format(wgpu::TextureFormat::Bgra8UnormSrgb),
            vec![
                wgpu::TextureFormat::Bgra8UnormSrgb,
                wgpu::TextureFormat::Bgra8Unorm,
            ]
        );
    }

    #[test]
    fn surface_view_formats_deduplicate_non_pair_formats_even_with_support_flag() {
        let mut caps = wgpu::DownlevelCapabilities::default();
        caps.flags
            .insert(wgpu::DownlevelFlags::SURFACE_VIEW_FORMATS);

        assert_eq!(
            select_surface_view_formats(wgpu::TextureFormat::Rgba16Float, &caps),
            vec![wgpu::TextureFormat::Rgba16Float]
        );
    }

    #[test]
    fn alpha_mode_prefers_post_then_pre_then_auto() {
        for opaque in [false, true] {
            assert_eq!(
                select_composite_alpha_mode(
                    &[
                        wgpu::CompositeAlphaMode::Inherit,
                        wgpu::CompositeAlphaMode::PreMultiplied,
                    ],
                    opaque,
                ),
                wgpu::CompositeAlphaMode::PreMultiplied
            );
            assert_eq!(
                select_composite_alpha_mode(
                    &[
                        wgpu::CompositeAlphaMode::Inherit,
                        wgpu::CompositeAlphaMode::PostMultiplied,
                    ],
                    opaque,
                ),
                wgpu::CompositeAlphaMode::PostMultiplied
            );
            assert_eq!(
                select_composite_alpha_mode(&[wgpu::CompositeAlphaMode::Inherit], opaque),
                wgpu::CompositeAlphaMode::Auto
            );
        }
        assert_eq!(
            select_composite_alpha_mode(
                &[
                    wgpu::CompositeAlphaMode::Opaque,
                    wgpu::CompositeAlphaMode::PreMultiplied,
                ],
                false,
            ),
            wgpu::CompositeAlphaMode::PreMultiplied
        );
        assert_eq!(
            select_composite_alpha_mode(
                &[
                    wgpu::CompositeAlphaMode::Opaque,
                    wgpu::CompositeAlphaMode::Inherit,
                ],
                false,
            ),
            wgpu::CompositeAlphaMode::Auto
        );
    }

    #[test]
    fn alpha_mode_is_opaque_for_opaque_content_when_supported() {
        // wgpu-hal's Metal capabilities: the layer is opaque only in Opaque mode.
        let metal = [
            wgpu::CompositeAlphaMode::Opaque,
            wgpu::CompositeAlphaMode::PostMultiplied,
        ];
        assert_eq!(
            select_composite_alpha_mode(&metal, true),
            wgpu::CompositeAlphaMode::Opaque
        );
        assert_eq!(
            select_composite_alpha_mode(&metal, false),
            wgpu::CompositeAlphaMode::PostMultiplied
        );
    }

    #[test]
    fn alpha_mode_defaults_to_auto_for_empty_capabilities() {
        for opaque in [false, true] {
            assert_eq!(
                select_composite_alpha_mode(&[], opaque),
                wgpu::CompositeAlphaMode::Auto
            );
        }
    }

    #[test]
    fn initial_surface_extent_clamps_zero_dimensions_to_one() {
        assert_eq!(
            initial_surface_extent(Dimensions {
                pixel_width: 0,
                pixel_height: 0,
                dpi: 96,
            }),
            (1, 1)
        );
    }

    #[test]
    fn initial_surface_extent_preserves_non_zero_dimensions() {
        assert_eq!(
            initial_surface_extent(Dimensions {
                pixel_width: 1280,
                pixel_height: 720,
                dpi: 96,
            }),
            (1280, 720)
        );
    }

    #[test]
    fn initial_surface_extent_clamps_large_dimensions_to_u32_max() {
        assert_eq!(
            initial_surface_extent(Dimensions {
                pixel_width: usize::MAX,
                pixel_height: usize::MAX,
                dpi: 96,
            }),
            (u32::MAX, u32::MAX)
        );
    }

    #[test]
    fn initial_surface_extent_clamps_each_axis_independently() {
        assert_eq!(
            initial_surface_extent(Dimensions {
                pixel_width: 0,
                pixel_height: usize::MAX,
                dpi: 96,
            }),
            (1, u32::MAX)
        );
    }

    #[test]
    fn resize_surface_extent_preserves_zero_dimensions() {
        assert_eq!(
            resize_surface_extent(Dimensions {
                pixel_width: 0,
                pixel_height: 0,
                dpi: 96,
            }),
            (0, 0)
        );
    }

    #[test]
    fn resize_surface_extent_clamps_large_dimensions_to_u32_max() {
        assert_eq!(
            resize_surface_extent(Dimensions {
                pixel_width: usize::MAX,
                pixel_height: usize::MAX,
                dpi: 96,
            }),
            (u32::MAX, u32::MAX)
        );
    }

    #[test]
    fn resize_surface_extent_clamps_each_axis_independently() {
        assert_eq!(
            resize_surface_extent(Dimensions {
                pixel_width: 0,
                pixel_height: usize::MAX,
                dpi: 96,
            }),
            (0, u32::MAX)
        );
    }

    #[test]
    fn same_extent_outdated_recovery_still_forces_configuration() {
        assert!(!should_configure_surface(
            (1280, 720),
            (1280, 720),
            (1280, 720),
            false,
        ));
        assert!(should_configure_surface(
            (1280, 720),
            (1280, 720),
            (1280, 720),
            true,
        ));
    }

    #[test]
    fn restoring_from_zero_reconfigures_even_to_prior_applied_extent() {
        assert!(should_configure_surface(
            (0, 0),
            (1280, 720),
            (1280, 720),
            false,
        ));
    }

    #[test]
    fn padded_readback_bytes_per_row_aligns_to_wgpu_requirement() {
        assert_eq!(padded_readback_bytes_per_row(0), 0);
        assert_eq!(padded_readback_bytes_per_row(1), 256);
        assert_eq!(padded_readback_bytes_per_row(64), 256);
        assert_eq!(padded_readback_bytes_per_row(65), 512);
    }

    #[test]
    fn padded_readback_bytes_per_row_saturates_at_largest_aligned_u32() {
        assert_eq!(
            padded_readback_bytes_per_row(u32::MAX),
            u32::MAX - (wgpu::COPY_BYTES_PER_ROW_ALIGNMENT - 1)
        );
    }

    #[test]
    fn copy_padded_readback_to_image_strips_row_padding() {
        let mut dest = Image::new(2, 2);
        let padded = [
            1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0,
        ];

        copy_padded_readback_to_image(&padded, 32, &mut dest);

        assert_eq!(
            dest.pixel_data_slice(),
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
        );
    }

    #[test]
    fn wait_for_webgpu_readback_map_retries_until_callback_completes() {
        k9::snapshot!(
            snapshot_readback_wait::<&'static str>(
                [Err(mpsc::RecvTimeoutError::Timeout), Ok(Ok(()))],
                [0, 5],
            ),
            "
ReadbackWaitSnapshot {
    result: \"ok\",
    poll_calls: 2,
    recv_timeouts_ms: [
        5,
        5,
    ],
}
"
        );
    }

    #[test]
    fn wait_for_webgpu_readback_map_times_out_at_deadline_boundary() {
        k9::snapshot!(
            snapshot_readback_wait::<&'static str>(
                [
                    Err(mpsc::RecvTimeoutError::Timeout),
                    Err(mpsc::RecvTimeoutError::Timeout),
                ],
                [0, 5, 20],
            ),
            "
ReadbackWaitSnapshot {
    result: \"timed out waiting for webgpu readback mapping\",
    poll_calls: 2,
    recv_timeouts_ms: [
        5,
        5,
    ],
}
"
        );
    }

    #[test]
    fn wait_for_webgpu_readback_map_reports_disconnected_callback() {
        k9::snapshot!(
            snapshot_readback_wait::<&'static str>(
                [Err(mpsc::RecvTimeoutError::Disconnected)],
                [0],
            ),
            "
ReadbackWaitSnapshot {
    result: \"webgpu readback mapping callback disconnected before completion\",
    poll_calls: 1,
    recv_timeouts_ms: [
        5,
    ],
}
"
        );
    }

    #[test]
    fn wait_for_webgpu_readback_map_propagates_callback_error() {
        let snapshot = snapshot_readback_wait::<&'static str>([Ok(Err("device lost"))], [0]);
        assert_eq!(
            snapshot.result,
            "mapping webgpu readback buffer failed: \"device lost\""
        );
        assert_eq!(snapshot.poll_calls, 1);
        assert_eq!(snapshot.recv_timeouts_ms, vec![5]);
    }

    #[test]
    fn wait_for_webgpu_readback_map_propagates_poll_error_before_waiting_on_channel() {
        let mut recv_called = false;
        let result = wait_for_webgpu_readback_map::<&'static str, _, _, _>(
            Duration::from_millis(20),
            Duration::from_millis(5),
            || Err(anyhow!("readback cancelled")),
            |_| {
                recv_called = true;
                Err(mpsc::RecvTimeoutError::Disconnected)
            },
            Instant::now,
        );

        assert_eq!(result.unwrap_err().to_string(), "readback cancelled");
        assert!(
            !recv_called,
            "poll failure/cancellation should return before waiting on the callback channel"
        );
    }
}
