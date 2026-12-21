//! Per-function body generation for advice-backed interceptors.
//!
//! Two shapes per exported function:
//! - Passthrough ([`build_passthrough`]): forwards arguments directly to the
//!   mirrored target import and returns its result unchanged.
//! - Intercepted ([`build_intercepted`]): runs the full `composable:interceptor`
//!   before/after protocol:
//!   - constructs an `invocation` resource with function name and `list<arg>`;
//!   - dispatches `before()`:
//!     - `proceed(list<arg>)`: unwraps any modified primitive/string args (keeping
//!       originals for complex args), calls target, calls `after(option<value>)`,
//!       and dispatches `after-action`:
//!       - `accept(option<value>)`: returns the (possibly modified) primitive/string
//!         value, or the target's actual result for complex return types;
//!       - `repeat(list<arg>)`: updates primitive/string args and loops back to
//!         construct a new `invocation`;
//!       - `error(string)`: drops `invocation` and traps;
//!     - `skip(option<value>)`: returns the advice-supplied value without calling
//!       target (traps for complex return types or mismatched/missing values);
//!     - `error(string)`: drops `invocation` and traps.

use anyhow::{Context, Result};
use composable_factory::emitter::Emitter;
use composable_factory::world::{
    ExportedFunction, ImportedFunction, Imports, Kind, Param, ReadVisitor, Type, Value, ValueSpec,
    arm,
};
use wasm_encoder::{BlockType, Instruction, ValType};

/// The qualified advice interface name imported by the generated interceptor.
const ADVICE_INTERFACE: &str = "composable:interceptor/advice@0.1.0";

/// Forward the export function directly to its mirrored target import.
pub fn build_passthrough(function: &ExportedFunction, imports: &Imports) -> Result<()> {
    let export_iface = function.interface().map(|i| i.export_name());
    let target = target_function(imports, export_iface.as_deref(), function.name())?;
    let args = receive_params(function)?;
    let result = target.call(&args)?;
    match (function.result(), result) {
        (Some(dest), Some(value)) => dest.value().write(&ValueSpec::from(value)),
        _ => Ok(()),
    }
}

/// Wrap the target call in the advice before/after protocol (including modified
/// `proceed` args, modified `accept` return values, `repeat` looping, `skip`,
/// and `error`).
pub fn build_intercepted(function: &ExportedFunction, imports: &Imports) -> Result<()> {
    let func_name = function.name().to_string();
    let export_iface = function.interface().map(|i| i.export_name());
    let target = target_function(imports, export_iface.as_deref(), &func_name)?;

    let received = receive_params(function)?;
    let target_params = target.params();

    // Establish per-param slots. Primitive/string params get writable local
    // slots initialized from the received args so `proceed` and `repeat` can
    // update them in place; complex params keep the received value untouched.
    let mut arg_slots: Vec<Value> = Vec::with_capacity(received.len());
    let mut mutable_params: Vec<(usize, Value, &'static str)> = Vec::new();
    for (pi, (recv, tparam)) in received.into_iter().zip(target_params).enumerate() {
        if let Some(case) = value_case(&recv.ty()) {
            let slot = tparam.value()?;
            slot.write(&ValueSpec::from(&recv))?;
            mutable_params.push((pi, slot.clone(), case));
            arg_slots.push(slot);
        } else {
            arg_slots.push(recv);
        }
    }

    let dest = function.result().map(|r| r.value());
    let body = function.body();

    // Main retry loop: `accept` and `skip` break out of `done`; `repeat`
    // branches back to `retry` after updating `arg_slots`.
    body.block("done", BlockType::Empty, || {
        body.loop_("retry", BlockType::Empty, || {
            let invocation = construct_invocation(function, imports, &func_name, &arg_slots)?;

            let before = advice_function(imports, "[method]invocation.before")?
                .call(std::slice::from_ref(&invocation))?
                .context("invocation.before must return a before-action")?;

            let args_for_proceed = arg_slots.clone();
            let mutable_for_proceed = mutable_params.clone();
            let inv_proceed = invocation.clone();
            let inv_skip = invocation.clone();
            let inv_error = invocation.clone();
            let dest_proceed = dest.clone();
            let dest_skip = dest.clone();
            let body_proceed = body.clone();
            let body_skip = body.clone();
            let body_error = body.clone();
            let target_iface = export_iface.clone();
            let target_func = func_name.clone();

            before.dispatch(vec![
                arm("proceed", move |proceed_args| {
                    if let Some(list) = proceed_args {
                        unwrap_args(&body_proceed, &list, &mutable_for_proceed)?;
                    }
                    let target_result =
                        target_function(imports, target_iface.as_deref(), &target_func)?
                            .call(&args_for_proceed)?;

                    let ret = ret_option(function, imports, target_result.clone())?;
                    let after = advice_function(imports, "[method]invocation.after")?
                        .call(&[inv_proceed.clone(), ret])?
                        .context("invocation.after must return an after-action")?;

                    after_dispatch(
                        &body_proceed,
                        &after,
                        &inv_proceed,
                        target_result,
                        dest_proceed,
                        &mutable_for_proceed,
                    )
                }),
                arm("skip", move |skipped| {
                    if let Some(dest) = dest_skip {
                        let opt = skipped.context("skip payload (option<value>) missing")?;
                        if let Some(value) = result_from_advice(&body_skip, &opt, &dest.ty())? {
                            dest.write(&ValueSpec::from(value))?;
                        }
                    }
                    inv_skip.drop()?;
                    body_skip.br("done")
                }),
                arm("error", move |_msg| {
                    inv_error.drop()?;
                    body_error.trap();
                    Ok(())
                }),
            ])
        })
    })
}

/// Dispatch an `after-action` inside the `proceed` arm.
fn after_dispatch(
    body: &Emitter,
    after: &Value,
    invocation: &Value,
    target_result: Option<Value>,
    dest: Option<Value>,
    mutable_params: &[(usize, Value, &'static str)],
) -> Result<()> {
    let inv_accept = invocation.clone();
    let inv_repeat = invocation.clone();
    let inv_error = invocation.clone();
    let body_accept = body.clone();
    let body_repeat = body.clone();
    let body_error = body.clone();
    let mutable_for_repeat = mutable_params.to_vec();

    after.dispatch(vec![
        arm("accept", move |accepted| {
            if let Some(dest) = dest {
                if value_case(&dest.ty()).is_some() {
                    // Primitive or string return: honor the advice's accepted value.
                    let opt = accepted.context("accept payload (option<value>) missing")?;
                    if let Some(value) = result_from_advice(&body_accept, &opt, &dest.ty())? {
                        dest.write(&ValueSpec::from(value))?;
                    }
                } else if let Some(src) = target_result {
                    // Complex return: always use the target's actual return value.
                    dest.write(&ValueSpec::from(src))?;
                }
            }
            inv_accept.drop()?;
            body_accept.br("done")
        }),
        arm("repeat", move |repeat_args| {
            if let Some(list) = repeat_args {
                unwrap_args(&body_repeat, &list, &mutable_for_repeat)?;
            }
            inv_repeat.drop()?;
            body_repeat.br("retry")
        }),
        arm("error", move |_msg| {
            inv_error.drop()?;
            body_error.trap();
            Ok(())
        }),
    ])
}

/// Walk a `list<arg>` returned by `proceed` or `repeat` and copy each
/// primitive/string element into its corresponding mutable param slot, trapping
/// if the advice supplied the wrong `value` variant case for a param.
fn unwrap_args(
    emitter: &Emitter,
    list: &Value,
    mutable_params: &[(usize, Value, &'static str)],
) -> Result<()> {
    if mutable_params.is_empty() {
        return Ok(());
    }
    let elem_idx = emitter.local(ValType::I32);
    let mut visitor = UnwrapArgsVisitor {
        emitter: emitter.clone(),
        elem_idx,
        mutable_params,
        in_value: false,
        current_case: None,
    };
    list.read_with(&mut visitor)
}

struct UnwrapArgsVisitor<'a> {
    emitter: Emitter,
    elem_idx: u32,
    mutable_params: &'a [(usize, Value, &'static str)],
    in_value: bool,
    current_case: Option<String>,
}

impl ReadVisitor for UnwrapArgsVisitor<'_> {
    fn begin_list(&mut self) -> Result<()> {
        self.emitter.emit(Instruction::I32Const(0));
        self.emitter.emit(Instruction::LocalSet(self.elem_idx));
        Ok(())
    }

    fn begin_field(&mut self, name: &str) -> Result<()> {
        self.in_value = name == "value";
        Ok(())
    }

    fn end_field(&mut self) -> Result<()> {
        self.in_value = false;
        Ok(())
    }

    fn begin_case(&mut self, name: &str) -> Result<()> {
        self.current_case = Some(name.to_string());
        Ok(())
    }

    fn end_case(&mut self) -> Result<()> {
        self.current_case = None;
        Ok(())
    }

    fn end_record(&mut self) -> Result<()> {
        self.emitter.emit(Instruction::LocalGet(self.elem_idx));
        self.emitter.emit(Instruction::I32Const(1));
        self.emitter.emit(Instruction::I32Add);
        self.emitter.emit(Instruction::LocalSet(self.elem_idx));
        Ok(())
    }

    fn on_other(&mut self, _kind: &str, value: Value) -> Result<()> {
        if !self.in_value {
            return Ok(());
        }
        let Some(case) = self.current_case.as_deref() else {
            return Ok(());
        };
        for (pi, slot, expected_case) in self.mutable_params {
            self.emitter.emit(Instruction::LocalGet(self.elem_idx));
            self.emitter.emit(Instruction::I32Const(*pi as i32));
            self.emitter.emit(Instruction::I32Eq);
            self.emitter.if_(BlockType::Empty, || {
                if case == *expected_case {
                    let narrowed = narrow_from_advice(&slot.ty(), value.clone())?;
                    slot.write(&ValueSpec::from(narrowed))
                } else {
                    self.emitter.trap();
                    Ok(())
                }
            })?;
        }
        Ok(())
    }
}

/// The mirrored target import corresponding to the exported function.
fn target_function(
    imports: &Imports,
    export_iface: Option<&str>,
    func: &str,
) -> Result<ImportedFunction> {
    match export_iface {
        Some(iface) => imports.interface(iface)?.function(func),
        None => imports.function(func),
    }
}

/// An advice interface function (constructor or resource method) by name.
fn advice_function(imports: &Imports, name: &str) -> Result<ImportedFunction> {
    imports.interface(ADVICE_INTERFACE)?.function(name)
}

/// Receive each parameter of `function` as a [`Value`].
fn receive_params(function: &ExportedFunction) -> Result<Vec<Value>> {
    function.params().iter().map(|p| p.receive()).collect()
}

/// Construct the advice `invocation` resource: `constructor(function-name, list<arg>)`.
fn construct_invocation(
    function: &ExportedFunction,
    imports: &Imports,
    func: &str,
    args: &[Value],
) -> Result<Value> {
    let params = function.params();
    let mut arg_specs = Vec::with_capacity(params.len());
    for (param, value) in params.into_iter().zip(args) {
        let ty = param.ty();
        arg_specs.push(ValueSpec::record([
            ("name", ValueSpec::string(param.name())),
            ("type-name", ValueSpec::string(type_name(&ty))),
            ("value", param_value_spec(&ty, value)?),
        ]));
    }

    let ctor = advice_function(imports, "[constructor]invocation")?;
    let args_list = ctor.param("args")?.value()?;
    args_list.write(&ValueSpec::list(arg_specs))?;
    let fname = ctor.param("function-name")?.value()?;
    fname.write(&ValueSpec::string(func))?;

    ctor.call(&[fname, args_list])?
        .context("invocation constructor must return a handle")
}

/// Marshal a value into the advice `value` variant spec.
fn param_value_spec(ty: &Type, value: &Value) -> Result<ValueSpec> {
    match value_case(ty) {
        None => Ok(ValueSpec::variant(
            "complex",
            ValueSpec::string(type_name(ty)),
        )),
        Some(case) => Ok(ValueSpec::variant(case, widen_to_advice(ty, value)?)),
    }
}

/// Build the `after(ret)` argument (`option<value>`).
fn ret_option(
    function: &ExportedFunction,
    imports: &Imports,
    result: Option<Value>,
) -> Result<Value> {
    let spec = match &result {
        Some(v) => {
            let ty = function
                .result()
                .context("intercepted function has no result")?
                .value()
                .ty();
            ValueSpec::some(param_value_spec(&ty, v)?)
        }
        None => ValueSpec::none(),
    };
    let ret = advice_function(imports, "[method]invocation.after")?
        .param("ret")?
        .value()?;
    ret.write(&spec)?;
    Ok(ret)
}

/// Unwrap a function's return value from an advice-supplied `option<value>`
/// (`skip` or `accept`), trapping if the return type is complex, `none`, or the
/// wrong `value` variant case.
fn result_from_advice(body: &Emitter, opt: &Value, result_ty: &Type) -> Result<Option<Value>> {
    let Some(case) = value_case(result_ty) else {
        body.trap();
        return Ok(None);
    };
    let value = opt.assert_case("some")?;
    let payload = value.assert_case(case)?;
    Ok(Some(narrow_from_advice(result_ty, payload)?))
}

/// Widen narrow integers to the advice `value` variant's 64-bit numeric arms.
fn widen_to_advice(ty: &Type, value: &Value) -> Result<Value> {
    let out_ty = match ty.kind() {
        Kind::S8 | Kind::S16 | Kind::S32 => wit_parser::Type::S64,
        Kind::U8 | Kind::U16 | Kind::U32 | Kind::Char => wit_parser::Type::U64,
        _ => return Ok(value.clone()),
    };
    value.coerce(out_ty)
}

/// Narrow a 64-bit advice numeric payload back to the function's real type.
fn narrow_from_advice(target_ty: &Type, value: Value) -> Result<Value> {
    let narrow_to = match target_ty.kind() {
        Kind::S8 => wit_parser::Type::S8,
        Kind::S16 => wit_parser::Type::S16,
        Kind::S32 => wit_parser::Type::S32,
        Kind::U8 => wit_parser::Type::U8,
        Kind::U16 => wit_parser::Type::U16,
        Kind::U32 => wit_parser::Type::U32,
        Kind::Char => wit_parser::Type::Char,
        _ => return Ok(value),
    };
    value.coerce(narrow_to)
}

/// The advice `value` variant case a WIT type maps to, or `None` for complex types.
fn value_case(ty: &Type) -> Option<&'static str> {
    match ty.kind() {
        Kind::String => Some("str"),
        Kind::S8 | Kind::S16 | Kind::S32 | Kind::S64 => Some("num-s64"),
        Kind::U8 | Kind::U16 | Kind::U32 | Kind::U64 | Kind::Char => Some("num-u64"),
        Kind::F32 => Some("num-f32"),
        Kind::F64 => Some("num-f64"),
        Kind::Bool => Some("boolean"),
        _ => None,
    }
}

/// Human-readable WIT type name for `arg.type-name` and `value::complex`.
fn type_name(ty: &Type) -> String {
    if let Some(name) = ty.name() {
        return name.to_string();
    }
    match ty.kind() {
        Kind::Bool => "bool".to_string(),
        Kind::U8 => "u8".to_string(),
        Kind::U16 => "u16".to_string(),
        Kind::U32 => "u32".to_string(),
        Kind::U64 => "u64".to_string(),
        Kind::S8 => "s8".to_string(),
        Kind::S16 => "s16".to_string(),
        Kind::S32 => "s32".to_string(),
        Kind::S64 => "s64".to_string(),
        Kind::F32 => "f32".to_string(),
        Kind::F64 => "f64".to_string(),
        Kind::Char => "char".to_string(),
        Kind::String => "string".to_string(),
        Kind::ErrorContext => "error-context".to_string(),
        Kind::List(inner) => format!("list<{}>", type_name(&inner)),
        Kind::FixedLengthList(inner, n) => format!("list<{}, {n}>", type_name(&inner)),
        Kind::Option(inner) => format!("option<{}>", type_name(&inner)),
        Kind::Result { ok, err } => match (ok, err) {
            (Some(ok), Some(err)) => format!("result<{}, {}>", type_name(&ok), type_name(&err)),
            (Some(ok), None) => format!("result<{}>", type_name(&ok)),
            (None, Some(err)) => format!("result<_, {}>", type_name(&err)),
            (None, None) => "result".to_string(),
        },
        Kind::Tuple(items) => {
            let inner: Vec<String> = items.iter().map(type_name).collect();
            format!("tuple<{}>", inner.join(", "))
        }
        Kind::Map(k, v) => format!("map<{}, {}>", type_name(&k), type_name(&v)),
        Kind::Future(Some(inner)) => format!("future<{}>", type_name(&inner)),
        Kind::Future(None) => "future".to_string(),
        Kind::Stream(Some(inner)) => format!("stream<{}>", type_name(&inner)),
        Kind::Stream(None) => "stream".to_string(),
        Kind::Handle(res) => type_name(&res),
        Kind::Record(_) => "record".to_string(),
        Kind::Variant(_) => "variant".to_string(),
        Kind::Enum(_) => "enum".to_string(),
        Kind::Flags(_) => "flags".to_string(),
        Kind::Resource => "resource".to_string(),
    }
}
