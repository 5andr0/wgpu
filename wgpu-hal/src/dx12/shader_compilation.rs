use alloc::{string::String, vec::Vec};
use core::ffi::CStr;
use std::path::PathBuf;

use crate::auxil::dxgi::result::HResult;
use crate::auxil::dyn_lib::DynLib;
use thiserror::Error;
use windows::{
    core::{Interface, PCSTR, PCWSTR},
    Win32::Graphics::Direct3D::{Dxc, Fxc, ID3DBlob, D3D_SHADER_MACRO},
};

pub(super) enum CompilerContainer {
    Fxc(CompilerFxc),
    DynamicDxc(CompilerDynamicDxc),
    #[cfg_attr(not(static_dxc), allow(unused))]
    StaticDxc(CompilerStaticDxc),
}

pub(super) struct CompilerFxc {
    fxc: FxcLib,
}

pub(super) struct CompilerDynamicDxc {
    denormal_mode: Option<wgt::DxcDenormalMode>,
    max_shader_model: wgt::DxcShaderModel,
    compiler: Dxc::IDxcCompiler3,
    // Drop both COM objects before their DLL and release the file lock last.
    validator300: Option<PinnedValidator300>,
    // Has to be held onto for the lifetime of the device otherwise shaders will fail to compile.
    // Only needed when using dynamic linking.
    _dxc: DxcLib,
    _file300: Option<std::fs::File>,
}

pub(super) struct CompilerStaticDxc {
    denormal_mode: Option<wgt::DxcDenormalMode>,
    max_shader_model: wgt::DxcShaderModel,
    compiler: Dxc::IDxcCompiler3,
}

#[derive(Debug, Error)]
pub(super) enum GetContainerError {
    #[error(transparent)]
    Device(#[from] crate::DeviceError),
    #[error("Failed to load {0}: {1}")]
    FailedToLoad(&'static str, libloading::Error),
}

impl CompilerContainer {
    pub(super) fn with_denormal_mode(
        mut self,
        mode: Option<wgt::DxcDenormalMode>,
    ) -> Result<Self, crate::InstanceError> {
        match &mut self {
            Self::Fxc(_) if mode.is_some() => {
                return Err(crate::InstanceError::new(String::from(
                    "An explicit DXC denormal mode requires DXC; FXC was selected",
                )));
            }
            Self::Fxc(_) => {}
            Self::DynamicDxc(compiler) => compiler.denormal_mode = mode,
            Self::StaticDxc(compiler) => compiler.denormal_mode = mode,
        }
        Ok(self)
    }

    pub(super) fn denormal_mode(&self) -> Option<wgt::DxcDenormalMode> {
        match self {
            Self::Fxc(_) => None,
            Self::DynamicDxc(compiler) => compiler.denormal_mode,
            Self::StaticDxc(compiler) => compiler.denormal_mode,
        }
    }

    /// Only the default denormal policy can use FXC. In Auto mode keep
    /// the DXC load error when there is no compatible fallback compiler.
    pub(super) fn select_fxc(
        mode: Option<wgt::DxcDenormalMode>,
        dxc_load_error: Option<GetContainerError>,
    ) -> Result<Self, crate::InstanceError> {
        if mode.is_some() {
            return Err(match dxc_load_error {
                Some(e) => {
                    crate::InstanceError::with_source(String::from("Failed to load dynamic DXC"), e)
                }
                None => crate::InstanceError::new(String::from(
                    "An explicit DXC denormal mode requires DXC; FXC was selected",
                )),
            });
        }
        Self::new_fxc()
            .map_err(|e| crate::InstanceError::with_source(String::from("Failed to load FXC"), e))
    }

    fn new_fxc() -> Result<Self, GetContainerError> {
        FxcLib::new_dynamic().map(|fxc| Self::Fxc(CompilerFxc { fxc }))
    }

    pub(super) fn new_dynamic_dxc(dxc_path: PathBuf) -> Result<Self, GetContainerError> {
        let dxc = DxcLib::new_dynamic(dxc_path)
            .map_err(|e| GetContainerError::FailedToLoad("dxcompiler.dll", e))?;

        let compiler = dxc.create_instance::<Dxc::IDxcCompiler3>()?;

        let (mut major, mut minor) = (1, 0);
        // DXC 1.0 didn't support this. If the cast fails assume it is DXC 1.0.
        if let Ok(version_info) = compiler.cast::<Dxc::IDxcVersionInfo>() {
            unsafe {
                version_info.GetVersion(&mut major, &mut minor).unwrap();
            }
        }

        Ok(Self::DynamicDxc(CompilerDynamicDxc {
            max_shader_model: wgt::DxcShaderModel::from_dxc_version(major, minor),
            denormal_mode: None,
            compiler,
            validator300: None,
            _dxc: dxc,
            _file300: None,
        }))
    }

    /// Creates a [`CompilerContainer`] that delegates to the statically-linked version of DXC.
    pub(super) fn new_static_dxc() -> Result<CompilerContainer, crate::DeviceError> {
        #[cfg(static_dxc)]
        {
            unsafe {
                let compiler = dxc_create_instance::<Dxc::IDxcCompiler3>(|clsid, iid, ppv| {
                    windows_core::HRESULT(mach_dxcompiler_rs::DxcCreateInstance(
                        clsid.cast(),
                        iid.cast(),
                        ppv,
                    ))
                })?;

                Ok(CompilerContainer::StaticDxc(CompilerStaticDxc {
                    max_shader_model: wgt::DxcShaderModel::V6_7,
                    denormal_mode: None,
                    compiler,
                }))
            }
        }
        #[cfg(not(static_dxc))]
        {
            panic!("Attempted to create a static DXC shader compiler, but the static-dxc feature was not enabled")
        }
    }

    pub(super) fn max_shader_model(&self) -> Option<wgt::DxcShaderModel> {
        match *self {
            CompilerContainer::Fxc(..) => None,
            CompilerContainer::DynamicDxc(CompilerDynamicDxc {
                max_shader_model, ..
            })
            | CompilerContainer::StaticDxc(CompilerStaticDxc {
                max_shader_model, ..
            }) => Some(max_shader_model),
        }
    }

    pub(super) fn compile(
        &self,
        device: &super::Device,
        source: &str,
        source_name: Option<&CStr>,
        raw_ep: &str,
        stage_bit: wgt::ShaderStages,
        full_stage: &str,
        shader_model: naga::back::hlsl::ShaderModel,
    ) -> Result<super::CompiledShader, crate::PipelineError> {
        validate_denormal_mode(self.denormal_mode(), shader_model)
            .map_err(|message| crate::PipelineError::Linkage(stage_bit, message.into()))?;
        match self {
            CompilerContainer::Fxc(CompilerFxc { fxc }) => compile_fxc(
                device,
                source,
                source_name,
                raw_ep,
                stage_bit,
                full_stage,
                fxc,
            ),
            CompilerContainer::DynamicDxc(CompilerDynamicDxc {
                compiler,
                validator300,
                ..
            }) => compile_dxc(
                device,
                source,
                source_name,
                raw_ep,
                stage_bit,
                full_stage,
                compiler,
                self.denormal_mode(),
                validator300.as_ref(),
            ),
            CompilerContainer::StaticDxc(CompilerStaticDxc { compiler, .. }) => compile_dxc(
                device,
                source,
                source_name,
                raw_ep,
                stage_bit,
                full_stage,
                compiler,
                self.denormal_mode(),
                None,
            ),
        }
    }
}

type D3DCompileFn = unsafe extern "system" fn(
    psrcdata: *const core::ffi::c_void,
    srcdatasize: usize,
    psourcename: PCSTR,
    pdefines: *const D3D_SHADER_MACRO,
    pinclude: *mut core::ffi::c_void,
    pentrypoint: PCSTR,
    ptarget: PCSTR,
    flags1: u32,
    flags2: u32,
    ppcode: *mut *mut core::ffi::c_void,
    pperrormsgs: *mut *mut core::ffi::c_void,
) -> windows_core::HRESULT;

#[derive(Debug)]
struct FxcLib {
    // `d3dcompile_fn` points into `_lib`, so `_lib` must be held for as long
    // as we want to keep compiling shaders with FXC.
    _lib: DynLib,
    d3dcompile_fn: D3DCompileFn,
}

impl FxcLib {
    const PATH: &str = "d3dcompiler_47.dll";

    fn new_dynamic() -> Result<Self, GetContainerError> {
        unsafe {
            let lib = DynLib::new(Self::PATH)
                .map_err(|e| GetContainerError::FailedToLoad(FxcLib::PATH, e))?;
            let d3dcompile_fn: D3DCompileFn = *lib.get::<D3DCompileFn>(c"D3DCompile".to_bytes())?;

            Ok(Self {
                _lib: lib,
                d3dcompile_fn,
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn compile(
        &self,
        source: &str,
        source_name: Option<&CStr>,
        raw_ep: &str,
        full_stage: &str,
        compile_flags: u32,
        shader_data: &mut Option<ID3DBlob>,
        error: &mut Option<ID3DBlob>,
    ) -> Result<windows_core::Result<()>, crate::DeviceError> {
        unsafe {
            let raw_ep = alloc::ffi::CString::new(raw_ep).unwrap();
            let full_stage = alloc::ffi::CString::new(full_stage).unwrap();

            // If no name has been set, D3DCompile wants the null pointer.
            let source_name = source_name
                .map(|cstr| cstr.as_ptr().cast())
                .unwrap_or(core::ptr::null());

            let shader_data: *mut Option<ID3DBlob> = shader_data;
            let error: *mut Option<ID3DBlob> = error;

            {
                profiling::scope!("Fxc::D3DCompile");
                Ok((self.d3dcompile_fn)(
                    source.as_ptr().cast(),
                    source.len(),
                    PCSTR(source_name),
                    core::ptr::null(),
                    core::ptr::null_mut(),
                    PCSTR(raw_ep.as_ptr().cast()),
                    PCSTR(full_stage.as_ptr().cast()),
                    compile_flags,
                    0,
                    shader_data.cast(),
                    error.cast(),
                )
                .ok())
            }
        }
    }
}

fn compile_fxc(
    device: &super::Device,
    source: &str,
    source_name: Option<&CStr>,
    raw_ep: &str,
    stage_bit: wgt::ShaderStages,
    full_stage: &str,
    fxc: &FxcLib,
) -> Result<super::CompiledShader, crate::PipelineError> {
    profiling::scope!("compile_fxc");
    let mut compile_flags = Fxc::D3DCOMPILE_ENABLE_STRICTNESS;
    if device
        .shared
        .private_caps
        .instance_flags
        .contains(wgt::InstanceFlags::DEBUG)
    {
        compile_flags |= Fxc::D3DCOMPILE_DEBUG | Fxc::D3DCOMPILE_SKIP_OPTIMIZATION;
    }

    let mut shader_data = None;
    let mut error = None;
    let hr = fxc.compile(
        source,
        source_name,
        raw_ep,
        full_stage,
        compile_flags,
        &mut shader_data,
        &mut error,
    )?;

    match hr {
        Ok(()) => {
            let shader_data = super::D3DBlob(shader_data.unwrap());
            Ok(unsafe { shader_data.as_slice() }.into())
        }
        Err(e) => {
            let mut full_msg = format!("FXC D3DCompile error ({e})");
            if let Some(error) = error {
                use core::fmt::Write as _;
                let message = unsafe {
                    core::slice::from_raw_parts(
                        error.GetBufferPointer().cast(),
                        error.GetBufferSize(),
                    )
                };
                let _ = write!(full_msg, ": {}", String::from_utf8_lossy(message));
            }
            Err(crate::PipelineError::Linkage(stage_bit, full_msg))
        }
    }
}

trait DxcObj: Interface {
    const CLSID: windows::core::GUID;
}
impl DxcObj for Dxc::IDxcCompiler3 {
    const CLSID: windows::core::GUID = Dxc::CLSID_DxcCompiler;
}
impl DxcObj for Dxc::IDxcUtils {
    const CLSID: windows::core::GUID = Dxc::CLSID_DxcUtils;
}
impl DxcObj for Dxc::IDxcValidator {
    const CLSID: windows::core::GUID = Dxc::CLSID_DxcValidator;
}

#[derive(Debug)]
struct DxcLib {
    lib: DynLib,
}

impl DxcLib {
    fn new_dynamic(lib_path: PathBuf) -> Result<Self, libloading::Error> {
        unsafe { DynLib::new(lib_path).map(|lib| Self { lib }) }
    }

    pub fn create_instance<T: DxcObj>(&self) -> Result<T, crate::DeviceError> {
        unsafe {
            type DxcCreateInstanceFn = unsafe extern "system" fn(
                rclsid: *const windows_core::GUID,
                riid: *const windows_core::GUID,
                ppv: *mut *mut core::ffi::c_void,
            )
                -> windows_core::HRESULT;

            let func: libloading::Symbol<DxcCreateInstanceFn> =
                self.lib.get(c"DxcCreateInstance".to_bytes())?;
            dxc_create_instance::<T>(|clsid, iid, ppv| func(clsid, iid, ppv))
        }
    }
}

/// Invokes the provided library function to create a DXC object.
unsafe fn dxc_create_instance<T: DxcObj>(
    f: impl Fn(
        *const windows_core::GUID,
        *const windows_core::GUID,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
) -> Result<T, crate::DeviceError> {
    let mut result__ = None;
    f(&T::CLSID, &T::IID, <*mut _>::cast(&mut result__))
        .ok()
        .into_device_result("DxcCreateInstance")?;
    result__.ok_or(crate::DeviceError::Unexpected)
}

/// Owned PCWSTR
#[allow(clippy::upper_case_acronyms)]
struct OPCWSTR {
    inner: Vec<u16>,
}

impl OPCWSTR {
    fn new(s: &str) -> Self {
        let mut inner: Vec<_> = s.encode_utf16().collect();
        inner.push(0);
        Self { inner }
    }

    fn ptr(&self) -> PCWSTR {
        PCWSTR(self.inner.as_ptr())
    }
}

fn get_output<T: Interface>(
    res: &Dxc::IDxcResult,
    kind: Dxc::DXC_OUT_KIND,
) -> Result<T, crate::DeviceError> {
    let mut result__: Option<T> = None;
    unsafe { res.GetOutput::<T>(kind, &mut None, <*mut _>::cast(&mut result__)) }
        .into_device_result("GetOutput")?;
    result__.ok_or(crate::DeviceError::Unexpected)
}

fn as_err_str(blob: &Dxc::IDxcBlobUtf8) -> Result<&str, crate::DeviceError> {
    let ptr = unsafe { blob.GetStringPointer() };
    let len = unsafe { blob.GetStringLength() };
    core::str::from_utf8(unsafe { core::slice::from_raw_parts(ptr.0, len) })
        .map_err(|_| crate::DeviceError::Unexpected)
}

// Validate the actual selected profile, not just the compiler's maximum profile.
fn validate_denormal_mode(
    mode: Option<wgt::DxcDenormalMode>,
    shader_model: naga::back::hlsl::ShaderModel,
) -> Result<(), &'static str> {
    if mode.is_some() && shader_model < naga::back::hlsl::ShaderModel::V6_2 {
        Err("An explicit DXC denormal mode requires shader model 6.2 or later")
    } else {
        Ok(())
    }
}

// The caller keeps the three owned UTF-16 strings alive through Compile. All other
// pointers refer to static strings. Leave the existing argument order intact for None.
fn dxc_arguments(
    source_name: Option<&OPCWSTR>,
    raw_ep: &OPCWSTR,
    full_stage: &OPCWSTR,
    debug: bool,
    enable_16bit: bool,
    denormal_mode: Option<wgt::DxcDenormalMode>,
) -> arrayvec::ArrayVec<PCWSTR, 15> {
    let mut compile_args = arrayvec::ArrayVec::<PCWSTR, 15>::new_const();
    if let Some(source_name) = source_name {
        compile_args.push(source_name.ptr());
    }
    compile_args.extend([
        windows::core::w!("-E"),
        raw_ep.ptr(),
        windows::core::w!("-T"),
        full_stage.ptr(),
        windows::core::w!("-HV"),
        windows::core::w!("2018"), // Use HLSL 2018, Naga doesn't supported 2021 yet.
        windows::core::w!("-no-warnings"),
        Dxc::DXC_ARG_ENABLE_STRICTNESS,
    ]);
    if debug {
        compile_args.push(Dxc::DXC_ARG_DEBUG);
        compile_args.push(Dxc::DXC_ARG_SKIP_OPTIMIZATIONS);
    }
    if enable_16bit {
        compile_args.push(windows::core::w!("-enable-16bit-types"));
    }
    if let Some(mode) = denormal_mode {
        compile_args.extend([
            windows::core::w!("-denorm"),
            match mode {
                wgt::DxcDenormalMode::Any => windows::core::w!("any"),
                wgt::DxcDenormalMode::Preserve => windows::core::w!("preserve"),
                wgt::DxcDenormalMode::FlushToZero => windows::core::w!("ftz"),
            },
        ]);
    }
    compile_args
}

#[allow(clippy::too_many_arguments)]
fn compile_dxc(
    device: &crate::dx12::Device,
    source: &str,
    source_name: Option<&CStr>,
    raw_ep: &str,
    stage_bit: wgt::ShaderStages,
    full_stage: &str,
    compiler: &Dxc::IDxcCompiler3,
    denormal_mode: Option<wgt::DxcDenormalMode>,
    validator300: Option<&PinnedValidator300>,
) -> Result<crate::dx12::CompiledShader, crate::PipelineError> {
    profiling::scope!("compile_dxc");

    // Ordinary defaults retain the original compiler body and argument order.
    let debug = device
        .shared
        .private_caps
        .instance_flags
        .contains(wgt::InstanceFlags::DEBUG)
        && !device
            .shared
            .private_caps
            .workarounds
            .avoid_shader_debug_info;
    let enable_16bit = device
        .features
        .intersects(wgt::Features::SHADER_F16 | wgt::Features::SHADER_I16);
    compile_dxc_body300(
        source,
        source_name,
        raw_ep,
        stage_bit,
        full_stage,
        compiler,
        denormal_mode,
        debug,
        enable_16bit,
        validator300,
    )
}

#[allow(clippy::too_many_arguments)]
fn compile_dxc_body300(
    source: &str,
    source_name: Option<&CStr>,
    raw_ep: &str,
    stage_bit: wgt::ShaderStages,
    full_stage: &str,
    compiler: &Dxc::IDxcCompiler3,
    denormal_mode: Option<wgt::DxcDenormalMode>,
    debug: bool,
    enable_16bit: bool,
    validator300: Option<&PinnedValidator300>,
) -> Result<super::CompiledShader, crate::PipelineError> {
    let source_name = source_name.and_then(|cstr| cstr.to_str().ok());
    let label300 = Prof300::on().then(|| {
        format!(
            "{full_stage} {raw_ep}{}",
            source_name.map_or(String::new(), |n| format!(" ({n})"))
        )
    });

    let source_name = source_name.and_then(sanitize_source_name);
    let source_name = source_name.as_deref().map(OPCWSTR::new);
    let raw_ep = OPCWSTR::new(raw_ep);
    let full_stage = OPCWSTR::new(full_stage);

    let base_args = dxc_arguments(
        source_name.as_ref(),
        &raw_ep,
        &full_stage,
        debug,
        enable_16bit,
        denormal_mode,
    );

    let version300 = validator300.map(|v| OPCWSTR::new(v.target));
    let mut compile_args = base_args.to_vec();
    if let Some(version) = &version300 {
        compile_args.extend([windows::core::w!("-validator-version"), version.ptr()]);
    }
    //104 qualification trace only. Exact compiler input and arguments; no compiler option changes.
    let trace104 = if let Some(root) = std::env::var_os("D2R_QUALIFICATION104_TRACE") {
        static NEXT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let root = PathBuf::from(root);
        std::fs::write(root.join(format!("dxc-{n}.hlsl")), source).expect("owned compiler trace");
        let args: Vec<String> = compile_args
            .iter()
            .map(|p| unsafe { p.to_string().expect("DXC UTF16 argument") })
            .collect();
        std::fs::write(root.join(format!("dxc-{n}.args.txt")), args.join("\n"))
            .expect("owned compiler args trace");
        Some((root, n))
    } else {
        None
    };

    // Only reuse validated output from the same qualified build, source and arguments.
    let cache300 = if trace104.is_none() {
        DxilCache300::new(source, &compile_args, validator300)
    } else {
        None
    };
    let read300 = std::time::Instant::now();
    if let Some(bytes) = cache300.as_ref().and_then(DxilCache300::read) {
        Prof300::hit(read300.elapsed());
        return Ok(bytes.into());
    }
    let prof300 = label300.map(|l| Prof300::begin(l, source.len()));

    let buffer = Dxc::DxcBuffer {
        Ptr: source.as_ptr().cast(),
        Size: source.len(),
        Encoding: Dxc::DXC_CP_UTF8.0,
    };

    let compile_res: Dxc::IDxcResult =
        unsafe { compiler.Compile(&buffer, Some(&compile_args), None) }
            .into_device_result("Compile")?;

    drop(compile_args);
    drop(source_name);
    drop(raw_ep);
    drop(full_stage);

    let err_blob = get_output::<Dxc::IDxcBlobUtf8>(&compile_res, Dxc::DXC_OUT_ERRORS)?;

    let len = unsafe { err_blob.GetStringLength() };
    if len != 0 {
        let err = as_err_str(&err_blob)?;
        return Err(crate::PipelineError::Linkage(
            stage_bit,
            format!("DXC compile error: {err}"),
        ));
    }

    let status = unsafe { compile_res.GetStatus() }.into_device_result("DXC status")?;
    status
        .ok()
        .map_err(|e| crate::PipelineError::Linkage(stage_bit, format!("DXC status: {e}")))?;
    let blob = get_output::<Dxc::IDxcBlob>(&compile_res, Dxc::DXC_OUT_OBJECT)?;
    let validate300 = std::time::Instant::now();
    if let Some(pinned) = validator300 {
        // Require an explicit validation pass in addition to normal compiler validation.
        let checked = unsafe {
            pinned
                .validator
                .Validate(&blob, Dxc::DxcValidatorFlags_InPlaceEdit)
        }
        .into_device_result("DXC Validate")?;
        let status = unsafe { checked.GetStatus() }.into_device_result("DXC validation status")?;
        status.ok().map_err(|e| {
            crate::PipelineError::Linkage(
                stage_bit,
                format!("qualified DXC validation failed: {e}"),
            )
        })?;
    }
    if let Some(p) = prof300 {
        p.end(validate300.elapsed(), unsafe { blob.GetBufferSize() });
    }

    let bytecode = unsafe {
        core::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    };
    if let Some(cache) = &cache300 {
        cache.write(bytecode);
    }
    if let Some((root, n)) = trace104 {
        std::fs::write(root.join(format!("dxc-{n}.dxil")), bytecode)
            .expect("owned compiler result trace");
    }
    Ok(bytecode.into())
}

/// Prepare a shader module label for use as DXC's input file name.
///
/// `compile_dxc` passes this as the first positional argument, which DXC reads
/// as the input file's path. Characters that it would misread there are mapped
/// to `-`: control characters and exotic whitespace, path separators, and
/// colons, which DXC takes for a drive designator when the name has no
/// separator.
///
/// The result is anchored to the current directory, so that a label starting
/// with `-` cannot be parsed as a command-line flag. An empty label would leave
/// a bare `./`, which would error since it is a directory, so we drop those.
fn sanitize_source_name(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }

    let name: String = name
        .chars()
        .map(|c| {
            let unsafe_char = c.is_control()
                || std::path::is_separator(c)
                || c == ':'
                || (c.is_whitespace() && c != ' ');
            if unsafe_char {
                '-'
            } else {
                c
            }
        })
        .collect();

    Some(format!("./{name}"))
}

#[cfg(test)]
mod tests {
    use super::sanitize_source_name;

    #[test]
    fn sanitize_source_name_anchors_to_current_dir() {
        assert_eq!(sanitize_source_name("shader").as_deref(), Some("./shader"));
        assert_eq!(
            sanitize_source_name("shader with spaces").as_deref(),
            Some("./shader with spaces")
        );
    }

    #[test]
    fn sanitize_source_name_replaces_path_syntax() {
        assert_eq!(
            sanitize_source_name("Renderer::shader").as_deref(),
            Some("./Renderer--shader")
        );
        assert_eq!(
            sanitize_source_name("renderer/shader").as_deref(),
            Some("./renderer-shader")
        );
        assert_eq!(
            sanitize_source_name("renderer\\shader").as_deref(),
            Some("./renderer-shader")
        );
        assert_eq!(
            sanitize_source_name("C:/shader").as_deref(),
            Some("./C--shader")
        );
    }

    #[test]
    fn sanitize_source_name_defuses_command_line_flags() {
        assert_eq!(sanitize_source_name("-foo").as_deref(), Some("./-foo"));
        assert_eq!(sanitize_source_name("/foo").as_deref(), Some("./-foo"));
    }

    #[test]
    fn sanitize_source_name_replaces_control_chars() {
        assert_eq!(
            sanitize_source_name("shader\twith\ttabs").as_deref(),
            Some("./shader-with-tabs")
        );
        assert_eq!(sanitize_source_name("a\nb").as_deref(), Some("./a-b"));
        assert_eq!(sanitize_source_name("a\u{7}b").as_deref(), Some("./a-b"));
    }

    #[test]
    fn sanitize_source_name_drops_empty() {
        assert_eq!(sanitize_source_name(""), None);
    }
}

#[cfg(test)]
mod denormal_mode_tests {
    use super::*;
    use naga::back::hlsl::ShaderModel;
    use wgt::DxcDenormalMode::{Any, FlushToZero, Preserve};

    #[test]
    fn denormal_arguments_preserve_defaults_and_optional_flags() {
        let name = OPCWSTR::new("./shader");
        let entry = OPCWSTR::new("main");
        let profile = OPCWSTR::new("cs_6_2");
        for named in [false, true] {
            for debug in [false, true] {
                for enable_16bit in [false, true] {
                    let mut expected = Vec::new();
                    if named {
                        expected.push("./shader");
                    }
                    expected.extend([
                        "-E",
                        "main",
                        "-T",
                        "cs_6_2",
                        "-HV",
                        "2018",
                        "-no-warnings",
                        "-Ges",
                    ]);
                    if debug {
                        expected.extend(["-Zi", "-Od"]);
                    }
                    if enable_16bit {
                        expected.push("-enable-16bit-types");
                    }
                    for (mode, value) in [
                        (None, None),
                        (Some(Any), Some("any")),
                        (Some(Preserve), Some("preserve")),
                        (Some(FlushToZero), Some("ftz")),
                    ] {
                        let args = dxc_arguments(
                            named.then_some(&name),
                            &entry,
                            &profile,
                            debug,
                            enable_16bit,
                            mode,
                        );
                        // All backing strings remain in scope during this inspection and Compile.
                        let actual: Vec<_> = args
                            .iter()
                            .map(|arg| unsafe { arg.to_string().unwrap() })
                            .collect();
                        let mut expected = expected.clone();
                        if let Some(value) = value {
                            expected.extend(["-denorm", value]);
                        }
                        assert_eq!(actual, expected);
                    }
                }
            }
        }
    }

    #[test]
    fn denormal_profile_requirements() {
        for profile in [
            ShaderModel::V5_1,
            ShaderModel::V6_0,
            ShaderModel::V6_1,
            ShaderModel::V6_2,
            ShaderModel::V6_7,
            ShaderModel::V6_8,
        ] {
            assert!(validate_denormal_mode(None, profile).is_ok());
            for mode in [Any, Preserve, FlushToZero] {
                assert_eq!(
                    validate_denormal_mode(Some(mode), profile).is_ok(),
                    profile >= ShaderModel::V6_2
                );
            }
        }
    }

    #[test]
    fn denormal_cache_identity() {
        use std::collections::HashSet;
        let mut keys = HashSet::new();
        for mode in [None, Some(Any), Some(Preserve), Some(FlushToZero)] {
            let key = || super::super::ShaderCacheKey {
                source: String::from("same HLSL"),
                entry_point: String::from("main"),
                stage: naga::ShaderStage::Compute,
                shader_model: ShaderModel::V6_2,
                denormal_mode: mode,
            };
            assert!(keys.insert(key()));
            assert!(!keys.insert(key()));
        }
        assert_eq!(keys.len(), 4);
    }

    #[test]
    fn denormal_fxc_rejects_explicit_modes() {
        // Compiler library only: no D3D12 device or adapter is created.
        assert!(CompilerContainer::new_fxc()
            .unwrap()
            .with_denormal_mode(None)
            .is_ok());
        for mode in [Any, Preserve, FlushToZero] {
            assert!(CompilerContainer::new_fxc()
                .unwrap()
                .with_denormal_mode(Some(mode))
                .is_err());
        }
    }

    #[cfg(static_dxc)]
    #[test]
    fn denormal_static_compiler_selection() {
        for mode in [None, Some(Any), Some(Preserve), Some(FlushToZero)] {
            let container = CompilerContainer::new_static_dxc()
                .unwrap()
                .with_denormal_mode(mode)
                .unwrap();
            assert_eq!(container.denormal_mode(), mode);
        }
    }

    #[test]
    fn denormal_auto_requires_dxc_only_for_explicit_modes() {
        let missing = || {
            let result =
                CompilerContainer::new_dynamic_dxc("nonexistent-wgpu-denormal-test.dll".into());
            match result {
                Err(e @ GetContainerError::FailedToLoad(..)) => Some(e),
                _ => panic!("expected missing compiler library"),
            }
        };
        for mode in [Any, Preserve, FlushToZero] {
            let Err(auto) = CompilerContainer::select_fxc(Some(mode), missing()) else {
                panic!("unexpected Auto fallback to FXC");
            };
            assert_eq!(auto.message, "Failed to load dynamic DXC");
            assert!(auto.source.is_some());
            let Err(explicit) = CompilerContainer::select_fxc(Some(mode), None) else {
                panic!("unexpected explicit FXC selection");
            };
            assert!(explicit.message.contains("FXC was selected"));
            assert!(explicit.source.is_none());
        }
        for error in [None, missing()] {
            assert!(matches!(
                CompilerContainer::select_fxc(None, error),
                Ok(CompilerContainer::Fxc(_))
            ));
        }
    }

    #[test]
    fn denormal_missing_dynamic_compiler() {
        assert!(matches!(
            CompilerContainer::new_dynamic_dxc("nonexistent-wgpu-denormal-test.dll".into()),
            Err(GetContainerError::FailedToLoad(..))
        ));
    }
}

#[cfg(test)]
mod denormal_compiler_tests {
    use super::*;

    // Run the test executable from a directory containing the desired DXC DLL.
    // This uses compiler COM APIs only; it never creates a graphics device.
    #[test]
    #[ignore = "requires dxcompiler.dll in the working directory"]
    fn denormal_actual_dxc() {
        let source = r#"
[noinline] float controlled(float x, float y) { precise float p = x * y; return p; }
float4 main(float4 x : TEXCOORD0) : SV_Target {
    return float4(controlled(x.x, x.y), x.z + x.w, 0.0, 1.0);
}
"#;
        let entry = OPCWSTR::new("main");
        let profile = OPCWSTR::new("ps_6_2");
        for (mode, value) in [
            (None, None),
            (Some(wgt::DxcDenormalMode::Any), Some("any")),
            (Some(wgt::DxcDenormalMode::Preserve), Some("preserve")),
            (Some(wgt::DxcDenormalMode::FlushToZero), Some("ftz")),
        ] {
            let container = CompilerContainer::new_dynamic_dxc(
                std::env::current_dir().unwrap().join("dxcompiler.dll"),
            )
            .unwrap()
            .with_denormal_mode(mode)
            .unwrap();
            assert_eq!(container.denormal_mode(), mode);
            let CompilerContainer::DynamicDxc(ref dxc) = container else {
                unreachable!()
            };
            let args = dxc_arguments(
                None,
                &entry,
                &profile,
                false,
                false,
                container.denormal_mode(),
            );
            //104 qualification trace only. Exact compiler input and arguments; no compiler option changes.
            let _trace104 = if let Some(root) = std::env::var_os("D2R_QUALIFICATION104_TRACE") {
                static NEXT: core::sync::atomic::AtomicUsize =
                    core::sync::atomic::AtomicUsize::new(0);
                let n = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                let root = PathBuf::from(root);
                std::fs::write(root.join(format!("dxc-{n}.hlsl")), source)
                    .expect("owned compiler trace");
                let args: Vec<String> = args
                    .iter()
                    .map(|p| unsafe { p.to_string().expect("DXC UTF16 argument") })
                    .collect();
                std::fs::write(root.join(format!("dxc-{n}.args.txt")), args.join("\n"))
                    .expect("owned compiler args trace");
                Some((root, n))
            } else {
                None
            };

            let buffer = Dxc::DxcBuffer {
                Ptr: source.as_ptr().cast(),
                Size: source.len(),
                Encoding: Dxc::DXC_CP_UTF8.0,
            };
            let result: Dxc::IDxcResult =
                unsafe { dxc.compiler.Compile(&buffer, Some(&args), None) }.unwrap();
            let errors = get_output::<Dxc::IDxcBlobUtf8>(&result, Dxc::DXC_OUT_ERRORS).unwrap();
            assert!(
                as_err_str(&errors).unwrap().is_empty(),
                "{}",
                as_err_str(&errors).unwrap()
            );
            let object = get_output::<Dxc::IDxcBlob>(&result, Dxc::DXC_OUT_OBJECT).unwrap();
            //104 qualification trace only. Exact compiler input and arguments; no compiler option changes.
            let _trace104 = if let Some(root) = std::env::var_os("D2R_QUALIFICATION104_TRACE") {
                static NEXT: core::sync::atomic::AtomicUsize =
                    core::sync::atomic::AtomicUsize::new(0);
                let n = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                let root = PathBuf::from(root);
                std::fs::write(root.join(format!("dxc-{n}.hlsl")), source)
                    .expect("owned compiler trace");
                let args: Vec<String> = args
                    .iter()
                    .map(|p| unsafe { p.to_string().expect("DXC UTF16 argument") })
                    .collect();
                std::fs::write(root.join(format!("dxc-{n}.args.txt")), args.join("\n"))
                    .expect("owned compiler args trace");
                Some((root, n))
            } else {
                None
            };

            let buffer = Dxc::DxcBuffer {
                Ptr: unsafe { object.GetBufferPointer() },
                Size: unsafe { object.GetBufferSize() },
                Encoding: 0,
            };
            let disassembly: Dxc::IDxcResult =
                unsafe { dxc.compiler.Disassemble(&buffer) }.unwrap();
            let text =
                get_output::<Dxc::IDxcBlobUtf8>(&disassembly, Dxc::DXC_OUT_DISASSEMBLY).unwrap();
            let text = as_err_str(&text).unwrap();
            std::println!("MODE {mode:?}\n{text}");
            let mut functions = 0;
            for line in text.lines().filter(|line| line.starts_with("define ")) {
                functions += 1;
                let attrs = if let Some((_, tail)) = line.rsplit_once('#') {
                    let group = tail.split_whitespace().next().unwrap();
                    let prefix = format!("attributes #{group} =");
                    text.lines().find(|line| line.starts_with(&prefix)).unwrap()
                } else {
                    ""
                };
                if let Some(value) = value {
                    assert!(attrs.contains(&format!("\"fp32-denorm-mode\"=\"{value}\"")));
                } else {
                    assert!(!attrs.contains("fp32-denorm-mode"));
                }
            }
            assert_eq!(functions, 2);
            assert!(text.contains("fmul float"));
            assert!(!text.contains("fmul fast"));
            assert!(text.contains("fadd fast"));
        }
    }
}

/// d2r clientload1300 (cold DXIL 0130; local authored patch, not for upstream): one stderr line per DXC compile that
/// missed the DXIL cache: the calling thread, stage and entry, compile and validation time, how many compiles were in
/// flight when it began, and the running totals of misses and cache hits. D2R_DXC_PROFILE300=0: no lines.
struct Prof300 {
    label: String,
    src: usize,
    t: std::time::Instant,
    inflight: u64,
}
static PROF300_INFLIGHT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static PROF300_MISSES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static PROF300_MISS_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static PROF300_HITS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static PROF300_HIT_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
impl Prof300 {
    fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("D2R_DXC_PROFILE300").is_none_or(|v| v != "0"))
    }
    fn hit(d: core::time::Duration) {
        use core::sync::atomic::Ordering::Relaxed;
        PROF300_HITS.fetch_add(1, Relaxed);
        PROF300_HIT_US.fetch_add(d.as_micros() as u64, Relaxed);
    }
    fn begin(label: String, src: usize) -> Self {
        let inflight = PROF300_INFLIGHT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        Self {
            label,
            src,
            t: std::time::Instant::now(),
            inflight,
        }
    }
    fn end(self, validate: core::time::Duration, out: usize) {
        use core::sync::atomic::Ordering::Relaxed;
        let total = self.t.elapsed();
        let n = PROF300_MISSES.fetch_add(1, Relaxed) + 1;
        let sum =
            PROF300_MISS_US.fetch_add(total.as_micros() as u64, Relaxed) + total.as_micros() as u64;
        let thread = std::thread::current();
        eprintln!(
            "dxc300 compile #{n}: {:.0} ms (validate {:.1} ms) {} on '{}', {} other(s) in flight; HLSL {} B -> DXIL {} B; misses {n} = {:.1} s, cache hits {} ({:.2} s read)",
            total.as_secs_f64() * 1e3,
            validate.as_secs_f64() * 1e3,
            self.label,
            thread.name().unwrap_or("unnamed"),
            self.inflight,
            self.src,
            out,
            sum as f64 / 1e6,
            PROF300_HITS.load(Relaxed),
            PROF300_HIT_US.load(Relaxed) as f64 / 1e6,
        );
    }
}
impl Drop for Prof300 {
    // also on an error return between begin and end
    fn drop(&mut self) {
        PROF300_INFLIGHT.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
    }
}
/// d2r P5 (prep1130, B12 start-up time; local authored patch, not for upstream): on-disk DXIL
/// result cache of the qualified compiler path, in `D2R_DXIL_CACHE_DIR` (unset or empty = off; the
/// viewer points it into the prepared cache). One file per compile: `<key>.dxil` = the DXIL bytes
/// followed by a reserved 32-byte trailer (zeros; it held their SHA-256 until deps-opus 1209 and is
/// not read: no hashing on load, user decision 2026-12-09). The key is the SHA-256 of the pinned
/// compiler build, validation mode, target version, every DXC argument and the HLSL source.
/// A file that is short or not a whole DXBC container (magic, container size field) is ignored
/// (compiled again and rewritten). Writes go to a temporary file renamed into place, so concurrent
/// compiles never read a partial file.
struct DxilCache300 {
    path: PathBuf,
}
/// loadperf1204: in-memory preloaded `DxilCache300` map (`D2R_DXIL_MEMCACHE1204=0`: off)
/// and solid Zstd-5 single-file `dxil300/bundle1204.zstb` archive (`D2R_DXIL_BUNDLE1204=0`: per-file `.dxil`).
/// Preloading the ~1.5 MB solid bundle on startup avoids 355 NTFS `CreateFileW` + Defender scans during `Scene::new`.
static DXIL_MEM_CACHE1204: std::sync::OnceLock<
    std::sync::RwLock<std::collections::HashMap<PathBuf, alloc::sync::Arc<[u8]>>>,
> = std::sync::OnceLock::new();
static DXIL_MEM_COUNT1204: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
static DXIL_BUNDLE_DIR1204: std::sync::OnceLock<std::sync::RwLock<Option<PathBuf>>> =
    std::sync::OnceLock::new();
static DXIL_BUNDLE_DIRTY1204: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static DXIL_FLUSH_SCHEDULED1204: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static DXIL_FLUSH_LOCK1204: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
static DXIL_LEGACY_PRUNE1204: std::sync::OnceLock<std::sync::Mutex<Vec<PathBuf>>> =
    std::sync::OnceLock::new();

const DXIL_BUNDLE_FILE1204: &str = "bundle1204.zstb";
const DXIL_BUNDLE_MAGIC1204: &[u8; 8] = b"D2DX1204";
const DXIL_BUNDLE_VER1204: u32 = 1;
const DXIL_ZSTD_LEVEL1204: i32 = 5;

fn dxil_memcache_on1204() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("D2R_DXIL_MEMCACHE1204").is_none_or(|v| v != "0"))
}

fn dxil_bundle_on1204() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    dxil_memcache_on1204()
        && *ON.get_or_init(|| std::env::var_os("D2R_DXIL_BUNDLE1204").is_none_or(|v| v != "0"))
}

fn dxil_mem_map1204(
) -> &'static std::sync::RwLock<std::collections::HashMap<PathBuf, alloc::sync::Arc<[u8]>>> {
    DXIL_MEM_CACHE1204.get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()))
}

fn dxil_bundle_dir_lock1204() -> &'static std::sync::RwLock<Option<PathBuf>> {
    DXIL_BUNDLE_DIR1204.get_or_init(|| std::sync::RwLock::new(None))
}

fn dxil_memcache_active_for1204(path: &std::path::Path) -> bool {
    if !dxil_memcache_on1204() {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    dxil_bundle_dir_lock1204()
        .read()
        .ok()
        .is_some_and(|d| d.as_deref() == Some(parent))
}

fn dxil_bundle_active_for1204(path: &std::path::Path) -> bool {
    dxil_bundle_on1204() && dxil_memcache_active_for1204(path)
}

static DXIL_PREWARM_JOIN1204: std::sync::OnceLock<
    std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
> = std::sync::OnceLock::new();

fn join_dxil_prewarm1204() {
    if let Some(m) = DXIL_PREWARM_JOIN1204.get() {
        let handle = m.lock().ok().and_then(|mut g| g.take());
        if let Some(h) = handle {
            let _ = h.join();
        }
    }
}

pub(super) fn dxil_memcache_warm1204() -> bool {
    dxil_memcache_on1204() && DXIL_MEM_COUNT1204.load(core::sync::atomic::Ordering::Relaxed) >= 16
}

/// Reserved 32-byte trailer after each cached DXIL (loose file and bundle entry): written as zeros and
/// never read. It held the SHA-256 of the DXIL until deps-opus 1209; the layout is kept so caches
/// written before still load (no hashing on load, user decision 2026-12-09).
const DXIL_TRAILER1204: usize = 32;

/// Structure of a DXBC container: the magic and the total container size (byte 24 of the header,
/// after the magic, the 16-byte container digest and the version) equal to the byte length.
/// The container digest is not computed.
fn dxbc_container1209(b: &[u8]) -> bool {
    b.len() >= 32
        && &b[..4] == b"DXBC"
        && u32::from_le_bytes([b[24], b[25], b[26], b[27]]) as usize == b.len()
}

/// A loose `.dxil` cache file without its reserved trailer, if the rest is a whole DXBC container.
fn read_dxil_file1204(path: &std::path::Path) -> Option<alloc::sync::Arc<[u8]>> {
    let mut b = std::fs::read(path).ok()?;
    if b.len() < DXIL_TRAILER1204 {
        return None;
    }
    b.truncate(b.len() - DXIL_TRAILER1204);
    if !dxbc_container1209(&b) {
        return None;
    }
    Some(b.into())
}

fn decode_dxil_bundle1204(
    dir: &std::path::Path,
    compressed: &[u8],
) -> Option<Vec<(PathBuf, alloc::sync::Arc<[u8]>)>> {
    use std::io::Read;
    // No XXH64 content checksum pass (ContentChecksum::None: no hashing on load, user decision
    // 2026-12-09); windows up to 2^27 bytes, as libzstd. A decoder panic on a corrupt bundle is a
    // cache miss, never a client crash.
    let mut plain = Vec::new();
    let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut frames = structured_zstd::decoding::StreamingDecoder::new(compressed);
        frames
            .decoder_mut()
            .set_content_checksum(structured_zstd::decoding::ContentChecksum::None);
        frames.read_to_end(&mut plain).map(drop)
    }));
    if decoded.is_err() {
        log::warn!(
            "DXIL bundle {}: zstd decoder panicked; treated as a cache miss",
            dir.display()
        );
    }
    decoded.ok()?.ok()?;
    if plain.len() < 16 || &plain[..8] != DXIL_BUNDLE_MAGIC1204 {
        return None;
    }
    if u32::from_le_bytes(plain[8..12].try_into().ok()?) != DXIL_BUNDLE_VER1204 {
        return None;
    }
    let count = u32::from_le_bytes(plain[12..16].try_into().ok()?) as usize;
    // Entries are not hashed (deps-opus 1209); each is checked for DXBC container structure only.
    let mut out = Vec::with_capacity(count.min(4096));
    let mut at = 16usize;
    for _ in 0..count {
        let nlen = u16::from_le_bytes(plain.get(at..at + 2)?.try_into().ok()?) as usize;
        at += 2;
        let name = core::str::from_utf8(plain.get(at..at + nlen)?).ok()?;
        at += nlen;
        let dlen = u32::from_le_bytes(plain.get(at..at + 4)?.try_into().ok()?) as usize;
        at += 4;
        let dxil = plain.get(at..at + dlen)?;
        at += dlen;
        // The reserved trailer (formerly the entry's SHA-256) is skipped, not read.
        plain.get(at..at + DXIL_TRAILER1204)?;
        at += DXIL_TRAILER1204;
        if dxbc_container1209(dxil) {
            out.push((dir.join(name), alloc::sync::Arc::from(dxil)));
        }
    }
    Some(out)
}

fn encode_dxil_bundle1204(entries: &[(String, alloc::sync::Arc<[u8]>)]) -> Option<Vec<u8>> {
    let approx: usize = 16
        + entries
            .iter()
            .map(|(n, b)| 6 + n.len() + b.len() + DXIL_TRAILER1204)
            .sum::<usize>();
    let mut plain = Vec::with_capacity(approx);
    plain.extend_from_slice(DXIL_BUNDLE_MAGIC1204);
    plain.extend_from_slice(&DXIL_BUNDLE_VER1204.to_le_bytes());
    plain.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (name, dxil) in entries {
        let nb = name.as_bytes();
        if nb.len() > u16::MAX as usize || dxil.len() > u32::MAX as usize {
            continue;
        }
        plain.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        plain.extend_from_slice(nb);
        plain.extend_from_slice(&(dxil.len() as u32).to_le_bytes());
        plain.extend_from_slice(dxil);
        plain.extend_from_slice(&[0u8; DXIL_TRAILER1204]);
    }
    // An encoder panic skips this bundle write (the shaders stay compiled in memory). The frame carries
    // the content size and no XXH64 content checksum (nothing is hashed on write or load, deps-opus 1209).
    let level = structured_zstd::encoding::CompressionLevel::from_level(DXIL_ZSTD_LEVEL1204);
    let packed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Option<Vec<u8>> {
        use std::io::Write;
        let mut enc = structured_zstd::encoding::StreamingEncoder::new(Vec::new(), level);
        enc.set_pledged_content_size(plain.len() as u64).ok()?;
        enc.set_content_checksum(false).ok()?;
        enc.write_all(&plain).ok()?;
        enc.finish().ok()
    }));
    if packed.is_err() {
        log::warn!("DXIL bundle: zstd encoder panicked; bundle write skipped");
    }
    packed.ok().flatten()
}

fn dxil_bundle_header_count1204(path: &std::path::Path) -> Option<usize> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut hdr = [0u8; 16];
    let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut dec =
            structured_zstd::decoding::StreamingDecoder::new(std::io::BufReader::new(file));
        dec.decoder_mut()
            .set_content_checksum(structured_zstd::decoding::ContentChecksum::None);
        dec.read_exact(&mut hdr)
    }));
    if read.is_err() {
        log::warn!(
            "DXIL bundle {}: zstd decoder panicked; header skipped",
            path.display()
        );
    }
    read.ok()?.ok()?;
    if &hdr[..8] != DXIL_BUNDLE_MAGIC1204 {
        return None;
    }
    if u32::from_le_bytes(hdr[8..12].try_into().ok()?) != DXIL_BUNDLE_VER1204 {
        return None;
    }
    Some(u32::from_le_bytes(hdr[12..16].try_into().ok()?) as usize)
}

pub(super) fn scan_dxil_cache1204(dir: &std::path::Path) -> (usize, u64, usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (0, 0, 0);
    };
    let old = |e: &std::fs::DirEntry| {
        e.metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|a| a.as_secs() > 3600)
    };
    let (mut n, mut bytes, mut removed) = (0usize, 0u64, 0usize);
    for e in rd.filter_map(|e| e.ok()) {
        let p = e.path();
        let ext = p.extension().and_then(|x| x.to_str());
        match ext {
            Some("zstb") => {
                bytes += e.metadata().map_or(0, |m| m.len());
                n += dxil_bundle_header_count1204(&p).unwrap_or(0);
            }
            Some("dxil") => {
                n += 1;
                bytes += e.metadata().map_or(0, |m| m.len());
            }
            Some("tmp") => {
                if old(&e) && std::fs::remove_file(&p).is_ok() {
                    removed += 1;
                }
            }
            _ => {}
        }
    }
    (n, bytes, removed)
}

pub(super) fn flush_dxil_bundle1204() {
    if !dxil_bundle_on1204() {
        return;
    }
    join_dxil_prewarm1204();
    let lock = DXIL_FLUSH_LOCK1204.get_or_init(|| std::sync::Mutex::new(()));
    let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    if !DXIL_BUNDLE_DIRTY1204.swap(false, core::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let Some(dir) = dxil_bundle_dir_lock1204()
        .read()
        .ok()
        .and_then(|d| d.clone())
    else {
        return;
    };
    let mut entries: Vec<(String, alloc::sync::Arc<[u8]>)> = {
        let Ok(map) = dxil_mem_map1204().read() else {
            return;
        };
        map.iter()
            .filter_map(|(p, b)| {
                if p.parent() == Some(dir.as_path()) {
                    let name = String::from(p.file_name()?.to_str()?);
                    Some((name, b.clone()))
                } else {
                    None
                }
            })
            .collect()
    };
    if entries.is_empty() {
        return;
    }
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let Some(encoded) = encode_dxil_bundle1204(&entries) else {
        DXIL_BUNDLE_DIRTY1204.store(true, core::sync::atomic::Ordering::Release);
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    static BN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
    let target = dir.join(DXIL_BUNDLE_FILE1204);
    let tmp = dir.join(format!(
        "bundle1204.{}-{}.tmp",
        std::process::id(),
        BN.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
    ));
    if std::fs::write(&tmp, &encoded).is_ok() && std::fs::rename(&tmp, &target).is_ok() {
        if let Some(prune) = DXIL_LEGACY_PRUNE1204.get() {
            if let Ok(mut list) = prune.lock() {
                for p in list.drain(..) {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
        DXIL_BUNDLE_DIRTY1204.store(true, core::sync::atomic::Ordering::Release);
    }
}

fn schedule_dxil_bundle_flush1204() {
    if DXIL_FLUSH_SCHEDULED1204.swap(true, core::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("dxil-bundle-flush1204".into())
        .spawn(|| {
            std::thread::sleep(core::time::Duration::from_millis(400));
            DXIL_FLUSH_SCHEDULED1204.store(false, core::sync::atomic::Ordering::Release);
            flush_dxil_bundle1204();
        });
}

/// Start background preloading of all well-formed `bundle1204.zstb` and legacy `.dxil` entries
/// in `dir` into `DXIL_MEM_CACHE1204`, and register `dir` for solid Zstd-5 bundle persistence.
pub(super) fn prewarm_dxil_cache1204(dir: PathBuf) {
    if !dxil_memcache_on1204() || dir.as_os_str().is_empty() {
        return;
    }
    join_dxil_prewarm1204();
    if let Ok(mut d) = dxil_bundle_dir_lock1204().write() {
        *d = Some(dir.clone());
    }
    let handle = std::thread::Builder::new()
        .name("dxil-memcache-prewarm1204".into())
        .spawn(move || {
            let mut batch: Vec<(PathBuf, alloc::sync::Arc<[u8]>)> = Vec::new();
            let mut migrated: Vec<PathBuf> = Vec::new();
            let bundle_path = dir.join(DXIL_BUNDLE_FILE1204);
            if dxil_bundle_on1204() {
                if let Ok(compressed) = std::fs::read(&bundle_path) {
                    if let Some(entries) = decode_dxil_bundle1204(&dir, &compressed) {
                        batch.extend(entries);
                    }
                }
            }
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.filter_map(|e| e.ok()) {
                    let p = dir.join(e.file_name());
                    if p.extension().and_then(|x| x.to_str()) != Some("dxil") {
                        continue;
                    }
                    if let Some(bytes) = read_dxil_file1204(&p) {
                        batch.push((p.clone(), bytes));
                        if dxil_bundle_on1204() {
                            migrated.push(p);
                        }
                    }
                }
            }
            if !batch.is_empty() {
                let n = batch.len();
                if let Ok(mut map) = dxil_mem_map1204().write() {
                    for (p, b) in batch {
                        map.entry(p).or_insert(b);
                    }
                    DXIL_MEM_COUNT1204.store(map.len(), core::sync::atomic::Ordering::Relaxed);
                } else {
                    DXIL_MEM_COUNT1204.fetch_add(n, core::sync::atomic::Ordering::Relaxed);
                }
            }
            if !migrated.is_empty() && dxil_bundle_on1204() {
                let prune = DXIL_LEGACY_PRUNE1204.get_or_init(|| std::sync::Mutex::new(Vec::new()));
                if let Ok(mut list) = prune.lock() {
                    list.extend(migrated);
                }
                DXIL_BUNDLE_DIRTY1204.store(true, core::sync::atomic::Ordering::Release);
                schedule_dxil_bundle_flush1204();
            }
        });
    if let Ok(h) = handle {
        let slot = DXIL_PREWARM_JOIN1204.get_or_init(|| std::sync::Mutex::new(None));
        if let Ok(mut g) = slot.lock() {
            *g = Some(h);
        }
    }
}

impl DxilCache300 {
    const VERSION: &'static [u8] = b"d2r-dxil-cache300 v1\0";
    fn new(
        source: &str,
        args: &[PCWSTR],
        validator300: Option<&PinnedValidator300>,
    ) -> Option<Self> {
        use sha2::{Digest, Sha256};
        let dir = std::env::var_os("D2R_DXIL_CACHE_DIR").filter(|d| !d.is_empty())?;
        let v = validator300?;
        let mut h = Sha256::new();
        h.update(Self::VERSION);
        for part in [v.compiler_id, "internal", v.target] {
            h.update((part.len() as u64).to_le_bytes());
            h.update(part.as_bytes());
        }
        h.update((args.len() as u64).to_le_bytes());
        for a in args {
            let a = unsafe { a.to_string() }.ok()?;
            h.update((a.len() as u64).to_le_bytes());
            h.update(a.as_bytes());
        }
        h.update((source.len() as u64).to_le_bytes());
        h.update(source.as_bytes());
        Some(Self {
            path: PathBuf::from(dir).join(format!("{:x}.dxil", h.finalize())),
        })
    }
    fn read(&self) -> Option<alloc::sync::Arc<[u8]>> {
        let use_mem = dxil_memcache_active_for1204(&self.path);
        if use_mem {
            if let Ok(map) = dxil_mem_map1204().read() {
                if let Some(hit) = map.get(&self.path) {
                    return Some(hit.clone());
                }
            }
        }
        let b = read_dxil_file1204(&self.path)?;
        if use_mem {
            if let Ok(mut map) = dxil_mem_map1204().write() {
                map.entry(self.path.clone()).or_insert_with(|| b.clone());
                DXIL_MEM_COUNT1204.store(map.len(), core::sync::atomic::Ordering::Relaxed);
            }
        }
        Some(b)
    }
    fn write(&self, bytes: &[u8]) {
        if dxil_memcache_active_for1204(&self.path) {
            if let Ok(mut map) = dxil_mem_map1204().write() {
                map.insert(self.path.clone(), alloc::sync::Arc::from(bytes));
                DXIL_MEM_COUNT1204.store(map.len(), core::sync::atomic::Ordering::Relaxed);
            }
        }
        if dxil_bundle_active_for1204(&self.path) {
            DXIL_BUNDLE_DIRTY1204.store(true, core::sync::atomic::Ordering::Release);
            schedule_dxil_bundle_flush1204();
            return;
        }
        let mut out = Vec::with_capacity(bytes.len() + DXIL_TRAILER1204);
        out.extend_from_slice(bytes);
        out.extend_from_slice(&[0u8; DXIL_TRAILER1204]);
        // d2r clientload1300 (first-start stall 2325; local authored patch, not for upstream): the file is
        // written by one background thread, so a slow file create (the host's C: create holds of about 60 s)
        // never holds the pipeline creation that compiled the shader, and with it the world open. A write
        // still pending when the process ends is lost; the next start compiles that shader again.
        // D2R_DXIL_CACHE_ASYNC300=0: written here, as before.
        let job = (self.path.clone(), out);
        let job = match Self::writer300() {
            Some(tx) => match tx.send(job) {
                Ok(()) => return,
                Err(std::sync::mpsc::SendError(job)) => job,
            },
            None => job,
        };
        Self::persist300(&job.0, &job.1);
    }
    fn writer300() -> Option<&'static std::sync::mpsc::Sender<(PathBuf, Vec<u8>)>> {
        static TX: std::sync::OnceLock<Option<std::sync::mpsc::Sender<(PathBuf, Vec<u8>)>>> =
            std::sync::OnceLock::new();
        TX.get_or_init(|| {
            if std::env::var("D2R_DXIL_CACHE_ASYNC300").is_ok_and(|v| v.trim() == "0") {
                return None;
            }
            let (tx, rx) = std::sync::mpsc::channel::<(PathBuf, Vec<u8>)>();
            std::thread::Builder::new()
                .name("d2r DXIL cache writer (300)".into())
                .spawn(move || {
                    for (path, out) in rx {
                        Self::persist300(&path, &out);
                    }
                })
                .ok()
                .map(|_| tx)
        })
        .as_ref()
    }
    fn persist300(path: &std::path::Path, out: &[u8]) {
        static NEXT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
        let Some(dir) = path.parent() else { return };
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        let n = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let tmp = path.with_extension(format!("{}-{n}.tmp", std::process::id()));
        if std::fs::write(&tmp, out).is_err() || std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

struct PinnedValidator300 {
    compiler_id: &'static str,
    target: &'static str,
    validator: Dxc::IDxcValidator,
}

// Keep validation in step with the highest shader model this backend can emit.
fn qualified_profile300(minor: u32) -> (&'static str, wgt::DxcShaderModel) {
    if minor >= 9 {
        ("1.9", wgt::DxcShaderModel::V6_9)
    } else {
        ("1.8", wgt::DxcShaderModel::V6_8)
    }
}

// The caller verifies the full SHA-256. Select its cache identity and expected interface minor.
fn compiler_build300(version: [u16; 4], size: u64, checksum: u32) -> Option<(&'static str, u32)> {
    match (version, size, checksum) {
        ([1, 8, 2502, 11], 14_316_920, 0x00db_6366) => Some((
            "78b5e21a91707b4a567ef281a519c52a45b709561202f54c5ad79c5a315847ed",
            8,
        )),
        ([1, 8, 2502, 11], 14_316_920, 0x00da_a3fc) => Some((
            "b855ee494c60a5dd0638d4574bc4d728c87fac5d415b9be3122058b5adefda77",
            8,
        )),
        ([1, 10, 2611, 19], 22_462_304, 0x0157_1f79) => Some((
            "518cca724267f5d89e1ab5610b70cdcb29311ed65bb9f20ce956f451e7245238",
            10,
        )),
        _ => None,
    }
}

/// File version of the root VS_FIXEDFILEINFO of `path`, read with version.dll (only the resource
/// section is mapped; the DLL is neither executed nor read whole).
fn file_version300(path: &std::path::Path) -> Option<[u16; 4]> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "version")]
    unsafe extern "system" {
        fn GetFileVersionInfoSizeW(name: *const u16, handle: *mut u32) -> u32;
        fn GetFileVersionInfoW(
            name: *const u16,
            handle: u32,
            len: u32,
            data: *mut core::ffi::c_void,
        ) -> i32;
        fn VerQueryValueW(
            block: *const core::ffi::c_void,
            sub_block: *const u16,
            out: *mut *mut core::ffi::c_void,
            len: *mut u32,
        ) -> i32;
    }
    let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut handle = 0u32;
    let size = unsafe { GetFileVersionInfoSizeW(name.as_ptr(), &mut handle) };
    if size == 0 {
        return None;
    }
    let mut block = vec![0u32; (size as usize).div_ceil(4)];
    if unsafe { GetFileVersionInfoW(name.as_ptr(), 0, size, block.as_mut_ptr().cast()) } == 0 {
        return None;
    }
    let root = [u16::from(b'\\'), 0];
    let (mut info, mut len) = (core::ptr::null_mut::<core::ffi::c_void>(), 0u32);
    if unsafe { VerQueryValueW(block.as_ptr().cast(), root.as_ptr(), &mut info, &mut len) } == 0
        || info.is_null()
        || len < 16
    {
        return None;
    }
    // VS_FIXEDFILEINFO: dwSignature 0xFEEF04BD, dwStrucVersion, dwFileVersionMS, dwFileVersionLS.
    let f = unsafe { core::slice::from_raw_parts(info.cast::<u32>(), 4) };
    if f[0] != 0xFEEF_04BD {
        return None;
    }
    Some([
        (f[2] >> 16) as u16,
        f[2] as u16,
        (f[3] >> 16) as u16,
        f[3] as u16,
    ])
}
fn locked300(
    path: &std::path::Path,
) -> Result<(std::fs::File, &'static str, u32), crate::DeviceError> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::windows::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .map_err(|_| crate::DeviceError::Unexpected)?;
    let version = file_version300(path).ok_or(crate::DeviceError::Unexpected)?;
    let size = file
        .metadata()
        .map_err(|_| crate::DeviceError::Unexpected)?
        .len();
    let mut field = |at| {
        let mut bytes = [0; 4];
        file.seek(SeekFrom::Start(at))
            .and_then(|_| file.read_exact(&mut bytes))
            .map_err(|_| crate::DeviceError::Unexpected)?;
        Ok::<_, crate::DeviceError>(u32::from_le_bytes(bytes))
    };
    let pe = u64::from(field(0x3c)?);
    let checksum = field(pe + 4 + 20 + 64)?;
    let (id, minor) = compiler_build300(version, size, checksum).ok_or_else(|| {
        log::warn!("unqualified DXC build: {}", path.display());
        crate::DeviceError::Unexpected
    })?;
    Ok((file, id, minor))
}

fn qualified_path300(
    compiler: &std::path::Path,
    validator: Option<&std::path::Path>,
) -> Result<PathBuf, crate::DeviceError> {
    let path = compiler
        .canonicalize()
        .map_err(|_| crate::DeviceError::Unexpected)?;
    if let Some(other) = validator {
        if other
            .canonicalize()
            .map_err(|_| crate::DeviceError::Unexpected)?
            != path
        {
            return Err(crate::DeviceError::Unexpected);
        }
    }
    Ok(path)
}

fn check_version300(object: &impl Interface, minor: u32) -> Result<(), crate::DeviceError> {
    let info = object
        .cast::<Dxc::IDxcVersionInfo>()
        .map_err(|_| crate::DeviceError::Unexpected)?;
    let (mut major, mut reported) = (0, 0);
    unsafe { info.GetVersion(&mut major, &mut reported) }
        .map_err(|_| crate::DeviceError::Unexpected)?;
    if (major, reported) != (1, minor) {
        return Err(crate::DeviceError::Unexpected);
    }
    Ok(())
}

fn loaded300(name: &str, expected: &std::path::Path) -> Result<(), crate::DeviceError> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut core::ffi::c_void;
        fn GetModuleFileNameW(module: *mut core::ffi::c_void, path: *mut u16, size: u32) -> u32;
    }
    let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let module = unsafe { GetModuleHandleW(name.as_ptr()) };
    if module.is_null() {
        return Err(crate::DeviceError::Unexpected);
    }
    let mut path = vec![0u16; 32768];
    let n = unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) } as usize;
    if n == 0 || n >= path.len() {
        return Err(crate::DeviceError::Unexpected);
    }
    let actual =
        PathBuf::from(String::from_utf16(&path[..n]).map_err(|_| crate::DeviceError::Unexpected)?)
            .canonicalize()
            .map_err(|_| crate::DeviceError::Unexpected)?;
    if actual != expected {
        return Err(crate::DeviceError::Unexpected);
    }
    Ok(())
}
impl CompilerContainer {
    pub(super) fn qualified_out_results300(&self) -> bool {
        matches!(self, Self::DynamicDxc(c) if c.validator300.is_some())
    }
    fn new_qualified300(dxc: &str, validator: Option<&str>) -> Result<Self, GetContainerError> {
        use std::path::Path;
        let path = qualified_path300(Path::new(dxc), validator.map(Path::new))?;
        let (file, compiler_id, minor) = locked300(&path)?;
        let dxc = DxcLib::new_dynamic(path.clone())
            .map_err(|e| GetContainerError::FailedToLoad("dxcompiler.dll", e))?;
        loaded300("dxcompiler.dll", &path)?;
        let compiler = dxc.create_instance::<Dxc::IDxcCompiler3>()?;
        let validator = dxc.create_instance::<Dxc::IDxcValidator>()?;
        check_version300(&compiler, minor)?;
        check_version300(&validator, minor)?;
        let (target, max_shader_model) = qualified_profile300(minor);
        Ok(Self::DynamicDxc(CompilerDynamicDxc {
            max_shader_model,
            denormal_mode: None,
            compiler,
            validator300: Some(PinnedValidator300 {
                compiler_id,
                target,
                validator,
            }),
            _dxc: dxc,
            _file300: Some(file),
        }))
    }
    pub(super) fn from_qualified_options300(
        options: &wgt::Dx12BackendOptions,
    ) -> Result<Self, crate::InstanceError> {
        if !options.experimental_arithmetic_control_out_results {
            return Err(crate::InstanceError::new(
                "out-result capability was not asserted".into(),
            ));
        }
        let wgt::Dx12Compiler::DynamicDxc { dxc_path } = &options.shader_compiler else {
            return Err(crate::InstanceError::new("out-result capability requires explicit qualified DynamicDxc; Auto/FXC/static refused".into()));
        };
        Self::new_qualified300(dxc_path, options.experimental_dxc_validator_path.as_deref())
            .map_err(|e| crate::InstanceError::with_source("qualified DXC refused".into(), e))?
            .with_denormal_mode(options.dxc_denormal_mode)
    }
}
/// CPU compiler proof using the identical argument builder, validation and compile body as pipelines.
/// No Instance, adapter, DXGI, device, audio or queue is constructed.
pub(super) fn cpu_compile300(
    options: &wgt::Dx12BackendOptions,
    source: &str,
    entry: &str,
    profile: &str,
) -> Result<Vec<u8>, String> {
    // CPU365: exact stage/profile selection before loading the compiler DLL.
    // Only the already-supported CPU SM6.2 contract is admitted here.
    let stage = match profile {
        "vs_6_2" => wgt::ShaderStages::VERTEX,
        "ps_6_2" => wgt::ShaderStages::FRAGMENT,
        "cs_6_2" => wgt::ShaderStages::COMPUTE,
        _ => return Err("CPU365 requires explicit vs_6_2, ps_6_2 or cs_6_2 profile".into()),
    };
    let container =
        CompilerContainer::from_qualified_options300(options).map_err(|e| format!("{e:?}"))?;
    let CompilerContainer::DynamicDxc(c) = &container else {
        unreachable!()
    };
    let shader_model = naga::back::hlsl::ShaderModel::V6_2;
    validate_denormal_mode(container.denormal_mode(), shader_model).map_err(String::from)?;
    let compiled = compile_dxc_body300(
        source,
        None,
        entry,
        stage,
        profile,
        &c.compiler,
        container.denormal_mode(),
        false,
        false,
        c.validator300.as_ref(),
    )
    .map_err(|e| format!("{e:?}"))?;
    Ok(compiled.0.to_vec())
}

#[cfg(test)]
mod experimental300_tests {
    use super::*;
    #[test]
    #[ignore = "requires a qualified x64 dxcompiler.dll in the working directory"]
    fn qualified_dxc_compiles_and_validates_without_a_second_library() {
        let options = wgt::Dx12BackendOptions {
            shader_compiler: wgt::Dx12Compiler::DynamicDxc {
                dxc_path: std::env::current_dir()
                    .unwrap()
                    .join("dxcompiler.dll")
                    .to_string_lossy()
                    .into_owned(),
            },
            experimental_arithmetic_control_out_results: true,
            ..Default::default()
        };
        let compiler = CompilerContainer::from_qualified_options300(&options).unwrap();
        assert!(compiler.qualified_out_results300());
        let CompilerContainer::DynamicDxc(ref dxc) = compiler else {
            unreachable!()
        };
        let profile = match compiler.max_shader_model() {
            Some(wgt::DxcShaderModel::V6_9) => "cs_6_9",
            Some(wgt::DxcShaderModel::V6_8) => "cs_6_8",
            other => panic!("unexpected shader model {other:?}"),
        };
        compile_dxc_body300(
            "[numthreads(1, 1, 1)] void main() {}",
            None,
            "main",
            wgt::ShaderStages::COMPUTE,
            profile,
            &dxc.compiler,
            None,
            false,
            false,
            dxc.validator300.as_ref(),
        )
        .unwrap();
        drop(compiler);
        for (profile, source) in [
            (
                "vs_6_2",
                "float4 main(float4 p : POSITION) : SV_Position { return p; }",
            ),
            (
                "ps_6_2",
                "float4 main() : SV_Target { return float4(1, 0, 0, 1); }",
            ),
            ("cs_6_2", "[numthreads(1, 1, 1)] void main() {}"),
        ] {
            let bytes = cpu_compile300(&options, source, "main", profile).unwrap();
            assert_eq!(&bytes[..4], b"DXBC");
            assert_ne!(&bytes[4..20], &[0; 16]);
        }
    }

    #[test]
    fn qualified_validator_path_is_optional_and_cannot_redirect() {
        let exe = std::env::current_exe().unwrap();
        let same = exe
            .parent()
            .unwrap()
            .join(".")
            .join(exe.file_name().unwrap());
        let path = qualified_path300(&exe, None).unwrap();
        assert_eq!(qualified_path300(&exe, Some(&same)).unwrap(), path);
        assert!(qualified_path300(&exe, exe.parent()).is_err());
    }

    #[test]
    fn qualified_compiler_builds_are_distinct() {
        let sdk = [1, 8, 2502, 11];
        let bin = compiler_build300(sdk, 14_316_920, 0x00db_6366).unwrap();
        let redist = compiler_build300(sdk, 14_316_920, 0x00da_a3fc).unwrap();
        let standalone = compiler_build300([1, 10, 2611, 19], 22_462_304, 0x0157_1f79).unwrap();
        assert_ne!(bin.0, redist.0);
        assert_ne!(redist.0, standalone.0);
        assert_eq!((bin.1, redist.1, standalone.1), (8, 8, 10));
        assert!(matches!(
            qualified_profile300(bin.1),
            ("1.8", wgt::DxcShaderModel::V6_8)
        ));
        assert!(matches!(
            qualified_profile300(standalone.1),
            ("1.9", wgt::DxcShaderModel::V6_9)
        ));
        assert_eq!(compiler_build300(sdk, 22_462_304, 0x0157_1f79), None);
        assert_eq!(compiler_build300(sdk, 14_316_920, 0), None);
    }

    #[test]
    fn experimental300_defaults_unknown_and_non_dynamic_refuse_before_loading() {
        let mut o = wgt::Dx12BackendOptions::default();
        assert!(!o.experimental_arithmetic_control_out_results);
        assert!(o.experimental_dxc_validator_path.is_none());
        assert!(CompilerContainer::from_qualified_options300(&o).is_err());
        o.experimental_arithmetic_control_out_results = true;
        for compiler in [
            wgt::Dx12Compiler::Auto,
            wgt::Dx12Compiler::Fxc,
            wgt::Dx12Compiler::StaticDxc,
        ] {
            o.shader_compiler = compiler;
            assert!(CompilerContainer::from_qualified_options300(&o).is_err());
        }
        o.shader_compiler = wgt::Dx12Compiler::DynamicDxc {
            dxc_path: "unknown300.dll".into(),
        };
        assert!(CompilerContainer::from_qualified_options300(&o).is_err());
    }
    #[test]
    fn experimental300_source_key_and_default_unmarked_output() {
        use naga::back::hlsl::{Options, PipelineOptions, ShaderModel, Writer};
        let m=naga::front::wgsl::parse_str("@vertex fn main(@location(0) x:vec4<f32>)->@builtin(position) vec4<f32>{return x*2.0;}").unwrap();
        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&m)
        .unwrap();
        let p = PipelineOptions {
            entry_point: Some((naga::ShaderStage::Vertex, "main".into())),
            multisampled: false,
        };
        let write = |enabled| {
            let o = Options {
                shader_model: ShaderModel::V6_2,
                experimental_arithmetic_control_out_results: enabled,
                ..Default::default()
            };
            let mut s = String::new();
            Writer::new(&mut s, &o, &p).write(&m, &info, None).unwrap();
            s
        };
        assert_eq!(write(false), write(true));
        let key = |source| super::super::ShaderCacheKey {
            source,
            entry_point: "main".into(),
            stage: naga::ShaderStage::Vertex,
            shader_model: ShaderModel::V6_2,
            denormal_mode: Some(wgt::DxcDenormalMode::FlushToZero),
        };
        let a = key(write(false));
        let b = key("changed out-result HLSL".into());
        assert!(a != b);
    }
}
