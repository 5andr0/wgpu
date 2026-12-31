#![cfg(all(feature = "wgsl-in", feature = "hlsl-out"))]

use naga::{back::hlsl, valid, *};

fn emit_with_isolation(module: &Module, isolate: bool) -> (String, usize) {
    let options = hlsl::Options {
        shader_model: hlsl::ShaderModel::V6_8,
        force_loop_bounding: false,
        experimental_arithmetic_control_out_results: true,
        ..Default::default()
    };
    let pipeline = hlsl::PipelineOptions::default();
    let mut text = String::new();
    let info = valid::Validator::new(valid::ValidationFlags::all(), valid::Capabilities::all())
        .validate(module)
        .unwrap();
    let refused = {
        let mut writer = hlsl::Writer::new(&mut text, &options, &pipeline);
        writer.set_experimental_arithmetic_control_inline_isolated(isolate);
        writer.write(module, &info, None).unwrap();
        writer
            .experimental_arithmetic_control_inline_refusals()
            .len()
    };
    (text, refused)
}

fn emit(module: &Module) -> String {
    emit_with_isolation(module, true).0
}

fn marked(source: &str) -> Module {
    let mut module = naga::front::wgsl::parse_str(source).unwrap();
    for function in module
        .functions
        .iter_mut()
        .map(|(_, f)| f)
        .chain(module.entry_points.iter_mut().map(|ep| &mut ep.function))
    {
        let handles: Vec<_> = function
            .named_expressions
            .iter()
            .filter_map(|(&handle, name)| name.starts_with("ctl_").then_some(handle))
            .collect();
        for handle in handles {
            function
                .expression_controls
                .insert(handle, ArithmeticControl::NoContraction);
        }
    }
    module
}

const STORAGE: &str = "@group(0) @binding(0) var<storage,read_write> output:array<vec4<f32>>;";

#[test]
fn inout_exp2_preserves_one_scalar_operation_and_operand_evaluation() {
    let source = format!(
        "{STORAGE} {}",
        r#"
        fn effect()->f32 { let old=output[0].x; output[0].x=old+1.; return old; }
        @compute @workgroup_size(1) fn main() {
            let x=effect();
            let ordinary=x*x;
            let exp_result=exp2(ordinary);
            output[0]=vec4<f32>(exp_result+exp_result);
        }
    "#
    );
    let mut module = marked(&source);
    let function = &mut module.entry_points[0].function;
    let handle = *function
        .named_expressions
        .iter()
        .find(|(_, name)| name.as_str() == "exp_result")
        .unwrap()
        .0;
    function
        .expression_controls
        .insert(handle, ArithmeticControl::Exp2F32NoRefactoringV1);
    let text = emit_with_isolation(&module, false).0;
    assert_eq!(text.matches("= effect();").count(), 1);
    assert_eq!(text.matches("[noinline]").count(), 1);
    assert!(text.contains("inout float operands[1]"));
    assert!(text.contains("precise float result = exp2(operands[0])"));
    assert_eq!(text.matches("= exp2(").count(), 1);
    assert!(text.find("float ordinary = ").unwrap() < text.find("gen_naga_operands[1]").unwrap());
    assert!(!text.contains("return result;"));
}

#[test]
fn inout_exp2_helper_is_inlined_when_isolated() {
    let exp2 = |body: &str| {
        let source = format!("{STORAGE} @compute @workgroup_size(1) fn main() {{ {body} }}");
        let mut module = marked(&source);
        let function = &mut module.entry_points[0].function;
        let handle = *function
            .named_expressions
            .iter()
            .find(|(_, name)| name.as_str() == "exp_result")
            .unwrap()
            .0;
        function
            .expression_controls
            .insert(handle, ArithmeticControl::Exp2F32NoRefactoringV1);
        let text = emit(&module);
        assert_eq!(text.matches("precise float result = exp2(").count(), 1);
        text
    };
    // The operand is a controlled product of two loads.
    let text = exp2(
        "let ctl_scaled = output[1].x * output[1].y; let exp_result = exp2(ctl_scaled);
        output[0] = vec4<f32>(exp_result * output[1].z);",
    );
    assert_eq!(text.matches("[noinline]").count(), 0, "{text}");
    // The operand is an ordinary product, which must stay ordinary.
    let text = exp2(
        "let scaled = output[1].x * output[1].y; let exp_result = exp2(scaled);
        output[0] = vec4<f32>(exp_result);",
    );
    assert_eq!(text.matches("[noinline]").count(), 1, "{text}");
}

fn check_atomic_load_continuing(address: &str) {
    for (kind, literal, scalar) in [("u32", "u", "uint"), ("i32", "i", "int")] {
        let declaration = if address == "workgroup" {
            format!("var<workgroup> counter: atomic<{kind}>;")
        } else {
            format!("@group(0) @binding(1) var<storage, read_write> counter: atomic<{kind}>;")
        };
        let source = format!(
            r#"
            {declaration}
            @group(0) @binding(0) var<storage, read_write> output: array<{kind}>;
            @compute @workgroup_size(1) fn main() {{
                atomicStore(&counter, 7{literal});
                loop {{
                    let sampled = atomicLoad(&counter);
                    let ctl_body = sampled + 1{literal};
                    continuing {{
                        output[0] = ctl_body + sampled;
                        break if true;
                    }}
                }}
            }}
            "#
        );
        let text = emit(&marked(&source));
        let declaration = format!("{scalar} sampled;");
        assert_eq!(text.matches(&declaration).count(), 1, "{text}");
        let declaration = text.find(&declaration).unwrap();
        let loop_start = text.find("while(true)").unwrap();
        let atomic_read = text.find("InterlockedOr(").unwrap();
        assert!(
            declaration < loop_start && loop_start < atomic_read,
            "{text}"
        );
        assert_eq!(text.matches("InterlockedOr(").count(), 1, "{text}");
        assert!(text[atomic_read..].contains(", 0, sampled);"), "{text}");
        assert!(text[loop_start..atomic_read].contains("sampled"), "{text}");
    }
}

#[test]
fn inout_atomic_workgroup_load_reuses_hoisted_storage_in_continuing() {
    check_atomic_load_continuing("workgroup");
}

#[test]
fn inout_atomic_storage_load_reuses_hoisted_storage_in_continuing() {
    check_atomic_load_continuing("storage");
}

const BUFFERS: &str = r#"
    struct Input { a: vec4<f32>, b: vec4<f32>, index: u32 }
    @group(0) @binding(0) var<storage, read_write> output: array<vec4<f32>>;
    @group(0) @binding(1) var<uniform> input: Input;
"#;

/// The rules by which DXC applies `precise` to vector components and local
/// variables. Every case has one controlled operation. `product` is an
/// uncontrolled multiplication, so a case keeps `[noinline]` exactly when
/// `precise` on the controlled result would reach `product`.
#[test]
fn inout_helpers_follow_dxc_value_rules() {
    const PRODUCT: &str = "let product = input.a.x * input.b.x;";
    const REGISTER: &str = "var r = vec4<u32>();";
    let cases = [
        // A component read sees through constructors and swizzles.
        (
            true,
            "compose-component",
            "let v = vec4<f32>(product, input.a.y, 0.0, 1.0); let ctl_r = v.y + input.a.z; output[0] = v + ctl_r;",
        ),
        (
            true,
            "compose-vector-component",
            "let v = vec4<f32>(vec2<f32>(product, input.a.y), input.a.zw); let ctl_r = v.y + v.w; output[0] = v + ctl_r;",
        ),
        (
            true,
            "swizzle-component",
            "let v = vec4<f32>(product, input.a.yzw); let w = v.yxwz; let ctl_r = w.zw.y + w.x; output[0] = w + ctl_r;",
        ),
        // A vector operation is one value, whichever component is read.
        (
            false,
            "negated-component",
            "let v = -vec2<f32>(product, input.a.y); let ctl_r = v.y + input.a.z; output[0] = vec4<f32>(v, ctl_r, 0.0);",
        ),
        (
            false,
            "bitcast-component",
            "let v = bitcast<vec2<f32>>(vec2<u32>(bitcast<u32>(product), input.index)); let ctl_r = v.y + input.a.z; output[0] = vec4<f32>(v, ctl_r, 0.0);",
        ),
        (
            false,
            "integer-component",
            "let v = vec2<u32>(bitcast<u32>(product), input.index) & vec2<u32>(255u); let ctl_r = bitcast<f32>(v.y) + input.a.z; output[0] = vec4<f32>(vec2<f32>(v), ctl_r, 0.0);",
        ),
        // A swizzle that is the operand of a vector operation reads its whole
        // source, including the components it does not select.
        (
            false,
            "swizzle-operand",
            "let v = vec4<f32>(product, input.a.yzw); let w = abs(v.yy); let ctl_r = w.x + input.a.z; output[0] = v + ctl_r;",
        ),
        // A local variable is read as the stores that reach the load.
        (
            true,
            "later-store",
            "var v = input.a.x; let ctl_r = v + input.a.y; v = ctl_r * input.b.x; output[0] = vec4<f32>(v);",
        ),
        (
            true,
            "overwritten-store",
            "var v = product; output[1] = vec4<f32>(v); v = input.a.x; let ctl_r = v + input.a.y; output[0] = vec4<f32>(ctl_r);",
        ),
        (
            true,
            "component-store",
            "var v = vec4<f32>(); v.x = product; v.y = input.a.y; let ctl_r = v.y + input.a.z; output[0] = v + ctl_r;",
        ),
        (
            true,
            "component-store-whole-load",
            "var v = vec4<f32>(); v.x = product; v.y = input.a.y; let w = v; let ctl_r = w.y + input.a.z; output[0] = w + ctl_r;",
        ),
        (
            true,
            "later-component-store",
            "var v = input.a; let w = v; let ctl_r = w.x + input.a.y; v.x = product; output[0] = v + ctl_r;",
        ),
        // Loaded and used as a vector, a variable is every component store
        // since the last store to the whole variable, and that store.
        (
            false,
            "register-other-component",
            "r.x = bitcast<u32>(product); r.y = input.index; let ctl_r = bitcast<vec2<f32>>(r.yy).x + input.a.z; output[0] = vec4<f32>(r) + ctl_r;",
        ),
        (
            false,
            "register-overwritten-component",
            "r.y = bitcast<u32>(product); output[1] = vec4<f32>(r); r.y = input.index; let ctl_r = bitcast<vec2<f32>>(r.yy).x + input.a.z; output[0] = vec4<f32>(ctl_r);",
        ),
        (
            false,
            "register-whole-store",
            "r = vec4<u32>(bitcast<u32>(product)); output[1] = vec4<f32>(r); r.x = 1u; r.y = input.index; r.z = 2u; r.w = 3u; let ctl_r = bitcast<vec2<f32>>(r.yy).x + input.a.z; output[0] = vec4<f32>(ctl_r);",
        ),
        (
            true,
            "register-component-read",
            "r.x = bitcast<u32>(product); r.y = input.index; let w = r; let ctl_r = bitcast<f32>(w.y) + input.a.z; output[0] = vec4<f32>(w) + ctl_r;",
        ),
        (
            true,
            "register-reset",
            "r.x = bitcast<u32>(product); output[1] = vec4<f32>(r); r = vec4<u32>(input.index); r.z = 1u; let ctl_r = bitcast<vec2<f32>>(r.yy).x + input.a.z; output[0] = vec4<f32>(ctl_r);",
        ),
        // A dynamic index makes every store to the variable visible to
        // every load of it.
        (
            false,
            "dynamic-component",
            "var v = input.a; let ctl_r = v.z + input.a.y; v[input.index] = product; output[0] = v + ctl_r;",
        ),
        (
            true,
            "array-element",
            "var v: array<f32, 3>; v[0] = product; v[1] = input.a.y; let ctl_r = v[1] + input.a.z; output[0] = vec4<f32>(v[0], v[1], v[2], ctl_r);",
        ),
        (
            false,
            "dynamic-element",
            "var v: array<f32, 3>; v[0] = product; v[1] = input.a.y; v[input.index] = input.a.z; let ctl_r = v[1] + input.a.z; output[0] = vec4<f32>(v[0], v[1], v[2], ctl_r);",
        ),
        // A conversion to an integer is written with a clamp.
        (
            false,
            "integer-conversion",
            "let ctl_r = f32(i32(input.a.x)) + input.a.z; output[0] = vec4<f32>(ctl_r + product);",
        ),
    ];
    for (inlined, name, body) in cases {
        let source = format!(
            "{BUFFERS} @compute @workgroup_size(1) fn main() {{ {PRODUCT} {REGISTER} {body} }}"
        );
        let text = emit(&marked(&source));
        assert_eq!(text.matches("precise ").count(), 1, "{name}");
        assert_eq!(
            text.matches("[noinline]").count(),
            usize::from(!inlined),
            "{name}"
        );
    }
}

/// The shape of a program translated from register-based bytecode: a
/// straight-line function that keeps every value in `vec4<u32>` registers,
/// writes them one component at a time and reads them back through swizzles
/// and bit casts. Every arithmetic operation up to the last one is
/// controlled; the last one reuses a register.
const REGISTER_MACHINE: &str = r#"
    struct Bank { rows: array<vec4<u32>, 4> }
    @group(0) @binding(0) var<uniform> bank: Bank;
    var<private> p_position: vec4<f32>;
    var<private> p_out: vec4<f32>;
    var<private> p_extra: vec4<f32>;
    fn function() {
        var r0 = vec4<u32>();
        var r1 = vec4<u32>();
        var r2 = vec4<u32>();
        let position = p_position;
        let raw = bitcast<vec4<u32>>(position);
        r0.x = raw.x;
        r0.y = raw.y;
        r0.z = raw.z;
        r0.w = raw.w;
        let e0 = r0;
        let ctl_dot = dot(bitcast<vec2<f32>>(e0.xy), vec2<f32>(0.36602542));
        r1.x = bitcast<u32>(ctl_dot);
        let e1 = r1;
        let row = bank.rows[3u];
        let ctl_sum = bitcast<vec2<f32>>(e1.xx) + bitcast<vec2<f32>>(row.xz);
        let u1 = bitcast<vec2<u32>>(ctl_sum);
        r1.x = u1.x;
        r1.y = u1.y;
        let e2 = r1;
        let u2 = bitcast<vec2<u32>>(floor(bitcast<vec2<f32>>(e2.xy)));
        r1.z = u2.x;
        r1.w = u2.y;
        let e3 = r1;
        let ctl_product = -bitcast<vec2<f32>>(e3.zw) * bitcast<vec2<f32>>(e3.xy);
        let u3 = bitcast<vec2<u32>>(ctl_product);
        r2.x = u3.x;
        r2.y = u3.y;
        let e4 = r2;
        r2.z = select(e4.x, e4.y, (e4.x & 0x80000000u) != 0u);
        let e5 = r2;
        let e6 = r0;
        let ctl_scale = bitcast<f32>(e5.z) * abs(bitcast<vec3<f32>>(e6.xyz)).z;
        r2 = vec4<u32>(e5.xy, bitcast<u32>(ctl_scale), 0x3f800000u);
        let e7 = r2;
        p_out = bitcast<vec4<f32>>(e7);
        let e8 = r0;
        r0 = bitcast<vec4<u32>>(bitcast<vec4<f32>>(e7) * position + bitcast<vec4<f32>>(e8));
        let e9 = r0;
        p_extra = bitcast<vec4<f32>>(e9);
    }
    struct Output { @builtin(position) position: vec4<f32>, @location(0) extra: vec4<f32> }
"#;

#[test]
fn inout_helpers_are_inlined_in_a_register_machine() {
    let noinline = |case: &str, source: &str| {
        let text = emit(&marked(source));
        assert_eq!(text.matches("precise ").count(), 4, "{case} {text}");
        text.matches("[noinline]").count()
    };
    let main = "@vertex fn main(@location(0) position: vec4<f32>) -> Output {
        p_position = position; function(); return Output(p_out, p_extra);
    }";
    let source = format!("{REGISTER_MACHINE} {main}");
    assert_eq!(noinline("inline-register-machine", &source), 0);

    // The same program with an uncontrolled operation stored to a register
    // before a controlled operation loads that register.
    let early = source.replace(
        "let e6 = r0;",
        "r0.w = bitcast<u32>(position.x * position.y); let e6 = r0;",
    );
    assert_ne!(early, source);
    assert_eq!(noinline("noinline-register-machine-early", &early), 4);
}

#[test]
fn inout_helpers_follow_call_sites() {
    let noinline = |case: &str, source: &str| {
        let text = emit(&marked(&format!("{BUFFERS} {source}")));
        assert_eq!(text.matches("precise ").count(), 1, "{case} {text}");
        text.matches("[noinline]").count()
    };
    // The shape the SPIR-V frontend produces: the entry point copies its
    // arguments to private variables and calls the function unconditionally.
    let callee = r#"
        var<private> p_in: vec4<f32>;
        var<private> p_out: f32;
        fn callee() { let ctl_r = p_in.x * p_in.y; p_out = ctl_r; }
    "#;
    let main = |body: &str| {
        format!(
            "{callee} @fragment fn main(@location(0) x: vec4<f32>) -> @location(0) f32 {{ {body} }}"
        )
    };
    let unconditional = main("p_in = x; callee(); return p_out * x.z;");
    assert_eq!(noinline("call-unconditional", &unconditional), 0);

    // DXC inlines `callee` into `main`, where `precise` also applies to the
    // comparison that the call depends on.
    let conditional = main("p_in = x; if x.z * x.w > 1.0 { callee(); } return p_out;");
    assert_eq!(noinline("call-conditional", &conditional), 1);

    // The entry point stores a computed value to the variable that is read.
    let computed = main("p_in = x * x; callee(); return p_out;");
    assert_eq!(noinline("call-computed-input", &computed), 1);

    // A call from another function is not followed further.
    let nested = format!(
        "{callee} fn middle() {{ callee(); }}
        @fragment fn main(@location(0) x: vec4<f32>) -> @location(0) f32 {{
            p_in = x; middle(); return p_out;
        }}"
    );
    assert_eq!(noinline("call-nested", &nested), 1);

    // An argument of the function is an arbitrary expression in its caller.
    let argument = r#"
        fn callee(v: vec4<f32>) -> f32 { let ctl_r = v.x * v.y; return ctl_r; }
        @fragment fn main(@location(0) x: vec4<f32>) -> @location(0) f32 {
            return callee(x * x);
        }
    "#;
    assert_eq!(noinline("call-argument", argument), 1);
}

#[test]
fn repacking_bitcasts_retain_the_precise_boundary() {
    for (operand, wrapped) in [
        ("bitcast<f32>(id.x)", false),
        ("bitcast<vec2<f32>>(id.xy).x", false),
        ("f32(bitcast<vec2<f16>>(id.x).x)", true),
        ("bitcast<f32>(vec2<f16>(id.xy))", true),
    ] {
        let source = format!(
            "enable f16;
             {STORAGE}
             @compute @workgroup_size(1)
             fn main(@builtin(global_invocation_id) id: vec3<u32>) {{
                 let ctl_value = {operand} + 1.0;
                 output[0] = vec4f(ctl_value);
             }}"
        );
        let m = marked(&source);
        let (ordinary, refusals) = emit_with_isolation(&m, false);
        assert_eq!(refusals, 0);
        assert_eq!(ordinary.matches("[noinline]").count(), 1, "{operand}");
        assert!(ordinary.contains("inout float operands[2]"), "{operand}");
        let (text, refusals) = emit_with_isolation(&m, true);
        assert_eq!(refusals, usize::from(wrapped), "{operand}");
        assert_eq!(
            text.matches("[noinline]").count(),
            usize::from(wrapped),
            "{operand}"
        );
        assert_eq!(text.contains("naga_bitcast_"), wrapped, "{operand}");
        assert_eq!(
            text.matches("precise float result = ").count(),
            1,
            "{operand}"
        );
        assert_eq!(
            text.contains("inout float operands[2]"),
            !wrapped,
            "{operand}"
        );
    }
}
