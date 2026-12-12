//! Execution-local correspondence, revision 2. No source-language provenance is stored.
//!
//! Handles are valid only for the exact input/output module pair of the reported
//! execution. Clone receipts with modules; invalidate reports on any subsequent
//! mutation. Callers must bind reports to their module identity and SHA256 of
//! SPIR-V words serialized as little-endian u32 bytes. No digest is invented here.
use crate::{Expression, Function, Handle};
use alloc::vec::Vec;

pub const REVISION: u32 = 2;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Owner {
    Function(Handle<Function>),
    EntryPoint(usize),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExpressionRef {
    pub owner: Owner,
    pub expression: Handle<Expression>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition<T> {
    Survives(T),
    Removed,
}
#[derive(Clone, Debug)]
pub struct HandleRemap<T> {
    pub old: Handle<T>,
    pub new: Disposition<Handle<T>>,
}
#[derive(Clone, Debug)]
pub struct OwnerRemap {
    pub old: Owner,
    pub new: Disposition<Owner>,
    pub expressions: Vec<(Handle<Expression>, Disposition<ExpressionRef>)>,
}
#[derive(Clone, Debug)]
pub struct CompactionReport {
    pub revision: u32,
    pub owners: Vec<OwnerRemap>,
    pub types: Vec<HandleRemap<crate::Type>>,
    pub globals: Vec<HandleRemap<crate::GlobalVariable>>,
    pub constants: Vec<HandleRemap<crate::Constant>>,
    pub overrides: Vec<HandleRemap<crate::Override>>,
    pub global_expressions: Vec<HandleRemap<Expression>>,
}
/// Exact direct instruction observed at emission, not reconstructed from words.
#[derive(Clone, Debug)]
pub struct EmittedArithmetic {
    pub producer: ExpressionRef,
    pub opcode: u32,
    pub type_id: u32,
    pub result_id: u32,
    pub arguments: [(ExpressionRef, u32); 2],
}
#[derive(Clone, Debug)]
pub enum EmittedValue {
    /// The owner was excluded by the writer's actual selection policy.
    OwnerNotEmitted,
    /// Owner emitted, but no cached value ID (dead or pointer-only expression).
    NoValueId,
    /// Terminal cached value only. May alias other expressions, or be the final
    /// result of multiple lowering instructions. Not a one-to-one instruction map.
    Value(u32),
}
#[derive(Clone, Debug)]
pub struct EmissionReport {
    pub exp2: Vec<EmittedExp2>,
    /// Every emitted GLSL.std.450 Floor (map-foliage849), with its actual control.
    pub floor: Vec<EmittedFloor>,
    /// Every emitted float comparison (map-foliage865), with its actual control.
    pub compare: Vec<EmittedCompare865>,
    /// map-foliage865c: the R2 carrier rewrite of this module (FloatControls2 modules only).
    pub r2_865: Option<R2Emission865>,
    /// map-foliage865c: every emitted GLSL Sin/Cos/InverseSqrt and OpFDiv, with its control.
    pub tolerance: Vec<EmittedTolerance865>,
    /// map-foliage865d (R3): every strict OpBitcast (expression, result id).
    pub strict_bitcasts865: Vec<(ExpressionRef, u32)>,
    pub revision: u32,
    pub values: Vec<(ExpressionRef, EmittedValue)>,
    /// Direct Add/Sub/Mul and float Dot only; other lowering is unfinished.
    pub arithmetic: Vec<EmittedArithmetic>,
}
#[derive(Clone, Debug)]
pub enum ImportedArithmetic {
    Direct {
        function_id: u32,
        result_id: u32,
        type_id: u32,
        producer: ExpressionRef,
        arguments: [(u32, ExpressionRef); 2],
    },
    /// No successful mapping is asserted for sign adaptation, spill/reload or
    /// an unexpected postprocessing change. The result ID remains inventoried.
    Unsupported { function_id: u32, result_id: u32 },
}
#[derive(Clone, Debug)]
pub struct ImportReport {
    /// Sample mapping capability; revision0/missing refuses sample joins.
    pub sample_revision: u32,
    pub samples648: Vec<ImportedSample648>,
    /// Additive selection/store trace revision; phi and spill functions refuse.
    pub flow_revision: u32,
    pub flow: Vec<ImportedFlow>,
    pub flow_adapted_functions: Vec<u32>,
    pub exp2: Vec<ImportedExp2>,
    /// Every imported GLSL.std.450 Floor (map-foliage849), with its final control.
    pub floor: Vec<ImportedFloor>,
    /// Every imported float comparison (map-foliage865), with its final control.
    pub compare: Vec<ImportedCompare865>,
    /// map-foliage865c: the R2 carrier controls consumed by this import.
    pub r2_865: Option<R2Import865>,
    /// map-foliage865c: every imported GLSL Sin/Cos/InverseSqrt and OpFDiv, with its control.
    pub tolerance: Vec<ImportedTolerance865>,
    /// map-foliage865d (R3): every strict OpBitcast (result id, expression), adjacency verified.
    pub strict_bitcasts865: Vec<(u32, ExpressionRef)>,
    pub revision: u32,
    /// Supported arithmetic inventory, including ordinary producers. Other
    /// opcodes and full value provenance are outside revision 1.
    pub arithmetic: Vec<ImportedArithmetic>,
}
/// Parser events retain original IDs and actual final IR handles. `direct`
/// refuses operand spills or postprocessing changes. Callers must also check
/// final statement placement and reject functions in `flow_adapted_functions`.
#[derive(Clone, Debug)]
pub enum ImportedFlow {
    /// A two-argument value call, checked against the final patched callee/result.
    BinaryCall {
        function_id: u32,
        callee_id: u32,
        callee: Handle<Function>,
        result_id: u32,
        result: ExpressionRef,
        argument_ids: [u32; 2],
        arguments: [ExpressionRef; 2],
        direct: bool,
    },
    Selection {
        function_id: u32,
        condition_id: u32,
        condition: ExpressionRef,
        direct: bool,
    },
    Store {
        function_id: u32,
        pointer_id: u32,
        value_id: u32,
        pointer: ExpressionRef,
        value: ExpressionRef,
        direct: bool,
    },
}
/// Classification for one requested producer. `ValueOnly` explicitly refuses
/// instruction-level correspondence (aliases and expanded lowering included).
#[derive(Clone, Copy, Debug)]
pub enum ArithmeticEmission<'a> {
    Direct(&'a EmittedArithmetic),
    ValueOnly(u32),
    OwnerNotEmitted,
    NoValueId,
    UnknownSource,
}
impl EmissionReport {
    pub fn producer(&self, source: ExpressionRef) -> ArithmeticEmission<'_> {
        if let Some(a) = self.arithmetic.iter().find(|a| a.producer == source) {
            return ArithmeticEmission::Direct(a);
        }
        match self
            .values
            .iter()
            .find(|(s, _)| *s == source)
            .map(|(_, v)| v)
        {
            Some(EmittedValue::Value(id)) => ArithmeticEmission::ValueOnly(*id),
            Some(EmittedValue::OwnerNotEmitted) => ArithmeticEmission::OwnerNotEmitted,
            Some(EmittedValue::NoValueId) => ArithmeticEmission::NoValueId,
            None => ArithmeticEmission::UnknownSource,
        }
    }
}

/// Actual OpExtInst GLSL.std.450 Exp2 event, with exactly one ordered argument.
/// Set ID identifies the emitted/imported GLSL.std.450 import, not source proof.
#[derive(Clone, Debug)]
pub struct EmittedExp2 {
    pub producer: ExpressionRef,
    pub type_id: u32,
    pub result_id: u32,
    pub set_id: u32,
    pub instruction: u32,
    pub arguments: [(ExpressionRef, u32); 1],
    pub control: Option<crate::ArithmeticControl>,
}
#[derive(Clone, Debug)]
pub enum ImportedExp2 {
    Direct {
        function_id: u32,
        type_id: u32,
        result_id: u32,
        set_id: u32,
        instruction: u32,
        producer: ExpressionRef,
        arguments: [(u32, ExpressionRef); 1],
        control: Option<crate::ArithmeticControl>,
    },
    Unsupported {
        function_id: u32,
        result_id: u32,
    },
}

/// Actual float comparison event (OpFOrd*/OpFUnord*, map-foliage865), with its two
/// ordered operands and actual control. No source provenance.
#[derive(Clone, Debug)]
pub struct EmittedCompare865 {
    pub producer: ExpressionRef,
    pub opcode: u32,
    pub type_id: u32,
    pub result_id: u32,
    pub arguments: [(ExpressionRef, u32); 2],
    pub control: Option<crate::ArithmeticControl>,
}
#[derive(Clone, Debug)]
pub enum ImportedCompare865 {
    Direct {
        function_id: u32,
        type_id: u32,
        result_id: u32,
        opcode: u32,
        producer: ExpressionRef,
        arguments: [(u32, ExpressionRef); 2],
        control: Option<crate::ArithmeticControl>,
    },
    Unsupported {
        function_id: u32,
        result_id: u32,
    },
}

/// map-foliage865c R2 (CARRIER_RULE870): float NoContraction targets written as FPFastMathMode 0x7,
/// integer NoContraction targets dropped, and the FPFastMathDefault f32 0x7000F constant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct R2Emission865 {
    pub fp_fast_math_0x7: Vec<u32>,
    pub dropped_integer_no_contraction: Vec<u32>,
    pub entry_ids: Vec<u32>,
    pub f32_type_id: u32,
    pub u32_type_id: u32,
    pub default_constant_id: u32,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct R2Import865 {
    /// (entry id, f32 type id, constant id) of every FPFastMathDefault 0x7000F.
    pub defaults: Vec<(u32, u32, u32)>,
    /// Every FPFastMathMode 0x7 target mapped back to NoContraction.
    pub fp_fast_math_0x7: Vec<u32>,
}

/// `kind` of an OpFDiv row (GLSL.std.450 rows use their instruction number).
pub const TOLERANCE_KIND_FDIV865: u32 = 0x10000 | 136;
#[derive(Clone, Debug)]
pub struct EmittedTolerance865 {
    pub producer: ExpressionRef,
    pub kind: u32,
    pub type_id: u32,
    pub result_id: u32,
    pub arguments: Vec<(ExpressionRef, u32)>,
    pub control: Option<crate::ArithmeticControl>,
}
#[derive(Clone, Debug)]
pub enum ImportedTolerance865 {
    Direct {
        function_id: u32,
        type_id: u32,
        result_id: u32,
        kind: u32,
        producer: ExpressionRef,
        arguments: Vec<(u32, ExpressionRef)>,
        control: Option<crate::ArithmeticControl>,
    },
    Unsupported {
        function_id: u32,
        result_id: u32,
    },
}

/// Actual OpExtInst GLSL.std.450 Floor event, with exactly one ordered argument.
/// Same shape and limits as [`EmittedExp2`]; no source provenance.
#[derive(Clone, Debug)]
pub struct EmittedFloor {
    pub producer: ExpressionRef,
    pub type_id: u32,
    pub result_id: u32,
    pub set_id: u32,
    pub instruction: u32,
    pub arguments: [(ExpressionRef, u32); 1],
    pub control: Option<crate::ArithmeticControl>,
}
#[derive(Clone, Debug)]
pub enum ImportedFloor {
    Direct {
        function_id: u32,
        type_id: u32,
        result_id: u32,
        set_id: u32,
        instruction: u32,
        producer: ExpressionRef,
        arguments: [(u32, ExpressionRef); 1],
        control: Option<crate::ArithmeticControl>,
    },
    Unsupported {
        function_id: u32,
        result_id: u32,
    },
}

/// Additive execution-local sample-result trace. No shader-source admission.
#[derive(Clone, Debug)]
pub enum ImportedSample648 {
    Direct {
        function_id: u32,
        sample_id: u32,
        sample_type_id: u32,
        result_id: u32,
        type_id: u32,
        sample: ExpressionRef,
        producer: ExpressionRef,
        coordinate: (u32, ExpressionRef),
        lod: (u32, ExpressionRef),
        coordinate_expression: Expression,
        lod_expression: Expression,
    },
    Unsupported {
        function_id: u32,
        sample_id: u32,
        result_id: u32,
    },
}
