mod example_wgsl;
#[cfg(all(feature = "serialize", feature = "deserialize", feature = "wgsl-in"))]
mod function_control_serialization;
mod snapshots;
mod spirv_capabilities;
mod spirv_debug_info;
mod spirv_matrix_parameters;
mod spirv_roundtrip;
mod validation;
mod wgsl_errors;

#[cfg(all(
    feature = "wgsl-in",
    feature = "spv-in",
    spv_out,
    hlsl_out,
    glsl_out,
    msl_out,
    wgsl_out
))]
mod exp2_control;

mod hlsl_inout;
mod no_contraction;

#[cfg(all(feature = "wgsl-in", feature = "hlsl-out"))]
fn assert_exp2_rejection(
    error: naga::valid::ValidationError,
    scalar: naga::Scalar,
    expression: naga::Handle<naga::Expression>,
) {
    use naga::valid::{ExpressionError, FunctionError, ValidationError};

    let ValidationError::Function { source, .. } = error else {
        panic!("expected a function validation error, got {error:?}");
    };
    // Exp2 has no f64 overload. Resolution fails before control validation.
    if scalar == naga::Scalar::F64 {
        assert!(
            matches!(
                source,
                FunctionError::Expression {
                    handle,
                    source: ExpressionError::Type(naga::proc::ResolveError::BuiltinArgumentsInvalid(ref builtin)),
                } if handle == expression && builtin == "Exp2"
            ),
            "{source:?}"
        );
    } else {
        assert!(
            matches!(
                source,
                FunctionError::InvalidArithmeticControl(handle) if handle == expression
            ),
            "{source:?}"
        );
    }
}
