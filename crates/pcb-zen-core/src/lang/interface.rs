use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use allocative::Allocative;
use pcb_sch::physical::PcbTypeIdDomain;
use starlark::{
    collections::SmallMap,
    environment::GlobalsBuilder,
    eval::{Arguments, Evaluator},
    starlark_complex_value, starlark_module,
    values::{
        Freeze, Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Trace, Value, ValueTyped,
        dict::StarlarkDict, starlark_value, typing::TypeInstanceId,
    },
};

use crate::lang::context::ContextValue;
use crate::lang::evaluator_ext::EvaluatorExt;
use crate::lang::net::{NetId, NetValue, instantiate_generated_net, validate_field};
use crate::lang::validation::validate_identifier_name;

/// Tracks both old (legacy UPPER) and new (modern) instance prefixes for moved directives.
#[derive(Debug, Clone, Default)]
pub(crate) struct InstancePrefix {
    old_style: String,
    new_style: String,
    assignment_inferable: bool,
}

impl InstancePrefix {
    #[inline]
    pub(crate) fn empty() -> Self {
        Self {
            assignment_inferable: true,
            ..Self::default()
        }
    }

    #[inline]
    pub(crate) fn from_root(root: &str) -> Self {
        Self {
            old_style: root.to_owned(),
            new_style: root.to_owned(),
            assignment_inferable: false,
        }
    }

    #[inline]
    fn join(prefix: &str, segment: &str) -> String {
        if prefix.is_empty() {
            segment.to_owned()
        } else {
            format!("{prefix}_{segment}")
        }
    }

    fn child(&self, field: &str) -> Self {
        Self {
            old_style: Self::join(&self.old_style, &field.to_ascii_uppercase()),
            new_style: Self::join(&self.new_style, field),
            assignment_inferable: self.assignment_inferable,
        }
    }

    fn net_names(&self, leaf: &str) -> (String, String) {
        if self.new_style.is_empty() {
            (format!("_{leaf}"), leaf.to_ascii_uppercase())
        } else {
            (
                Self::join(&self.new_style, leaf),
                Self::join(&self.old_style, &leaf.to_ascii_uppercase()),
            )
        }
    }
}

/// Recursively unregister nets owned by an interface/template expression.
pub(crate) fn unregister_template_owned_nets<'v>(value: Value<'v>, ctx: &ContextValue) {
    if let Some(net) = value.downcast_ref::<NetValue<'v>>() {
        if net.is_template_owned() {
            ctx.unregister_net(net.id());
        }
    } else if let Some(interface) = value.downcast_ref::<InterfaceValue<'v>>() {
        for field_value in interface.fields.values() {
            unregister_template_owned_nets(*field_value, ctx);
        }
    }
}

/// Clone a Net template with prefix application and aliasing preservation within one instantiation.
fn clone_net_template<'v>(
    template: Value<'v>,
    prefix: &InstancePrefix,
    field_name_opt: Option<&str>,
    should_register: bool,
    cloned_nets: &mut HashMap<NetId, Value<'v>>,
    heap: Heap<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    let template_net = template
        .downcast_ref::<NetValue<'v>>()
        .ok_or_else(|| anyhow::anyhow!("Expected Net template, got {}", template.get_type()))?;
    let source_id = template_net.id();
    if let Some(&existing) = cloned_nets.get(&source_id) {
        return Ok(existing);
    }

    let fresh = template_net.with_new_id(heap);
    let cloned_net = fresh.downcast_ref::<NetValue<'v>>().unwrap();
    let net_name = compute_net_name(
        prefix,
        template_net.template_name_opt(),
        field_name_opt,
        eval,
    );

    let final_name = if should_register && let Some(ctx) = eval.context_value() {
        ctx.register_net(
            cloned_net.id(),
            &net_name,
            prefix.assignment_inferable,
            cloned_net.net_kind_name(),
        )?
    } else {
        net_name
    };

    let result = heap
        .alloc(NetValue {
            name: final_name,
            assignment_inferable: prefix.assignment_inferable,
            was_bound: cloned_net.cloned_bound_marker(),
            inferred_name: OnceLock::new(),
            ..cloned_net.clone()
        })
        .to_value();
    cloned_nets.insert(source_id, result);
    Ok(result)
}

fn compute_net_name<'v>(
    prefix: &InstancePrefix,
    template_name: Option<&str>,
    field_name: Option<&str>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> String {
    let (new_name, old_name) = prefix.net_names(template_name.or(field_name).unwrap_or("NET"));
    if old_name != new_name
        && let Some(ctx) = eval.context_value()
    {
        ctx.add_moved_directive(old_name, new_name.clone(), true);
    }
    new_name
}

fn clone_interface_inner<'v>(
    instance: Value<'v>,
    prefix: &InstancePrefix,
    should_register: bool,
    cloned_nets: &mut HashMap<NetId, Value<'v>>,
    heap: Heap<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    let iv = instance
        .downcast_ref::<InterfaceValue<'v>>()
        .ok_or_else(|| anyhow::anyhow!("expected InterfaceValue, got {}", instance.get_type()))?;
    let mut fields = SmallMap::with_capacity(iv.fields.len());
    for (name, &val) in iv.fields.iter() {
        let cloned = match val.get_type() {
            "Net" => clone_net_template(
                val,
                prefix,
                Some(name),
                should_register,
                cloned_nets,
                heap,
                eval,
            )?,
            "InterfaceValue" => clone_interface_inner(
                val,
                &prefix.child(name),
                should_register,
                cloned_nets,
                heap,
                eval,
            )?,
            _ => val,
        };
        fields.insert(name.clone(), cloned);
    }
    Ok(heap
        .alloc(InterfaceValue {
            fields,
            generated_fields: iv.generated_fields.clone(),
            instance_root_name: iv.instance_root_name.clone(),
            factory: iv.factory,
        })
        .to_value())
}

fn create_field_value<'v>(
    field_name: &str,
    field_spec: Value<'v>,
    provided_value: Option<Value<'v>>,
    prefix: &InstancePrefix,
    should_register: bool,
    heap: Heap<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    if let Some(value) = validate_field(field_name, field_spec, provided_value, eval)? {
        return Ok(value);
    }
    let child_prefix = prefix.child(field_name);
    match field_spec.get_type() {
        "InterfaceValue" => clone_interface_inner(
            field_spec,
            &child_prefix,
            should_register,
            &mut HashMap::new(),
            heap,
            eval,
        ),
        "Net" => clone_net_template(
            field_spec,
            prefix,
            Some(field_name),
            should_register,
            &mut HashMap::new(),
            heap,
            eval,
        ),
        "NetType" => {
            let new_name = compute_net_name(prefix, None, Some(field_name), eval);
            instantiate_generated_net(
                field_spec,
                new_name,
                should_register,
                prefix.assignment_inferable,
                eval,
            )
        }
        _ => instantiate_interface(field_spec, &child_prefix, should_register, heap, eval),
    }
}

fn create_interface_instance<'v>(
    factory: &InterfaceFactory<'v>,
    factory_value: Value<'v>,
    provided_values: SmallMap<String, Value<'v>>,
    prefix: &InstancePrefix,
    should_register: bool,
    heap: Heap<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    let mut fields = SmallMap::with_capacity(factory.fields.len());
    let mut generated_fields = Vec::new();
    for (field_name, &field_spec) in factory.fields.iter() {
        let provided = provided_values.get(field_name).copied();
        if provided.is_none() {
            generated_fields.push(field_name.clone());
        }
        let field_value = create_field_value(
            field_name,
            field_spec,
            provided,
            prefix,
            should_register,
            heap,
            eval,
        )?;
        fields.insert(field_name.clone(), field_value);
    }

    // DiffPair-shaped interfaces carry their impedance on the P/N nets themselves.
    if let Some(impedance) = fields.get("impedance").copied().filter(|v| !v.is_none())
        && let [Some(p), Some(n)] =
            ["P", "N"].map(|leg| fields.get(leg).and_then(|v| NetValue::from_value(*v)))
    {
        for (leg, net) in [("P", p), ("N", n)] {
            fields.insert(
                leg.to_owned(),
                net.with_property("differential_impedance", impedance, heap),
            );
        }
    }

    let instance = heap
        .alloc(InterfaceValue {
            fields,
            generated_fields,
            instance_root_name: (!prefix.assignment_inferable).then(|| prefix.new_style.clone()),
            factory: factory_value,
        })
        .to_value();

    if let Some(post_init_fn) = factory.post_init_fn.filter(|v| !v.is_none()) {
        eval.eval_function(post_init_fn, &[instance], &[])?;
    }
    Ok(instance)
}

#[derive(Debug, Allocative)]
pub struct InterfaceTypeData {
    name: String,
    id: TypeInstanceId,
}

#[derive(Clone, Debug, Trace, ProvidesStaticType, NoSerialize, Allocative, Freeze)]
pub struct InterfaceFactory<'v> {
    #[freeze(identity)]
    id: TypeInstanceId,
    #[freeze(identity)]
    #[allocative(skip)]
    #[trace(unsafe_ignore)]
    interface_type_data: OnceLock<Arc<InterfaceTypeData>>,
    fields: SmallMap<String, Value<'v>>,
    post_init_fn: Option<Value<'v>>,
}

starlark_complex_value!(pub InterfaceFactory);

#[starlark_value(type = "InterfaceFactory")]
impl<'v> StarlarkValue<'v> for InterfaceFactory<'v> {
    fn invoke(
        this: ValueTyped<'v, Self>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let mut provided_values = SmallMap::with_capacity(this.fields.len());
        let mut instance_name_opt: Option<String> = None;

        let mut pos = args.positions(eval.heap())?;
        if let Some(name_val) = pos.next() {
            if pos.next().is_some() {
                return Err(starlark::Error::new_other(anyhow::anyhow!(
                    "Function `InterfaceInstance` expects at most 1 positional argument"
                )));
            }
            let name_str = name_val.unpack_str().ok_or_else(|| {
                starlark::Error::new_other(anyhow::anyhow!("Interface name must be a string"))
            })?;
            validate_identifier_name(name_str, "Interface name")?;
            instance_name_opt = Some(name_str.to_owned());
        }
        for (k, v) in args.names_map()? {
            let key = k.as_str();
            if key == "name" {
                if instance_name_opt.is_some() {
                    return Err(starlark::Error::new_other(anyhow::anyhow!(
                        "Function `InterfaceInstance` received duplicate parameter `name`"
                    )));
                }
                let name_str = v.unpack_str().ok_or_else(|| {
                    starlark::Error::new_other(anyhow::anyhow!("Interface name must be a string"))
                })?;
                validate_identifier_name(name_str, "Interface name")?;
                instance_name_opt = Some(name_str.to_owned());
            } else if this.fields.contains_key(key) {
                provided_values.insert(key.to_owned(), v);
            } else {
                return Err(starlark::Error::new_other(anyhow::anyhow!(
                    "Function `InterfaceInstance` received unexpected parameter `{key}`"
                )));
            }
        }

        let prefix = instance_name_opt
            .as_deref()
            .map_or_else(InstancePrefix::empty, InstancePrefix::from_root);
        create_interface_instance(
            &this,
            this.to_value(),
            provided_values,
            &prefix,
            true,
            eval.heap(),
            eval,
        )
    }

    fn eval_type(_this: &Self) -> Option<starlark::typing::Ty> {
        Some(<InterfaceValue as StarlarkValue>::get_type_starlark_repr())
    }

    fn export_as(
        this: &Self,
        variable_name: &str,
        _eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<()> {
        this.interface_type_data.get_or_init(|| {
            Arc::new(InterfaceTypeData {
                name: variable_name.to_owned(),
                id: this.id,
            })
        });
        Ok(())
    }

    fn dir_attr(this: &Self) -> Vec<String> {
        this.fields.keys().cloned().collect()
    }
}

impl<'v> std::fmt::Display for InterfaceFactory<'v> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(type_data) = self.interface_type_data.get() {
            return f.write_str(&type_data.name);
        }
        write!(f, "interface(")?;
        for (i, (name, &val)) in self.fields.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            if val.downcast_ref::<InterfaceFactory<'v>>().is_some() {
                write!(f, "{name}: {val}")?;
            } else {
                write!(f, "{name}: {}", val.get_type())?;
            }
        }
        write!(f, ")")
    }
}

impl<'v> InterfaceFactory<'v> {
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value<'v>)> {
        self.fields.iter().map(|(k, v)| (k.as_str(), v))
    }
}

#[derive(Clone, Debug, Trace, ProvidesStaticType, Allocative, Freeze, serde::Serialize)]
#[repr(C)]
pub struct InterfaceValue<'v> {
    fields: SmallMap<String, Value<'v>>,
    #[serde(skip)]
    generated_fields: Vec<String>,
    #[serde(skip)]
    instance_root_name: Option<String>,
    #[serde(skip)]
    factory: Value<'v>,
}

starlark_complex_value!(pub InterfaceValue);

#[starlark_value(type = "InterfaceValue")]
impl<'v> StarlarkValue<'v> for InterfaceValue<'v> {
    fn get_attr(this: &Self, attr: &str, _heap: Heap<'v>) -> Option<Value<'v>> {
        this.fields.get(attr).copied()
    }

    fn dir_attr(this: &Self) -> Vec<String> {
        this.fields.keys().cloned().collect()
    }

    fn export_as(
        this: &Self,
        variable_name: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<()> {
        this.export_as_inner(variable_name, eval)
    }
}

impl<'v> InterfaceValue<'v> {
    #[inline]
    pub fn fields(&self) -> &SmallMap<String, Value<'v>> {
        &self.fields
    }

    #[inline]
    pub fn factory(&self) -> &Value<'v> {
        &self.factory
    }

    fn export_as_inner(
        &self,
        variable_name: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<()> {
        if self.instance_root_name.is_some() {
            return Ok(());
        }
        for (field_name, field_value) in self.fields.iter() {
            if !self.generated_fields.contains(field_name) {
                continue;
            }
            if let Some(net) = field_value.downcast_ref::<NetValue<'v>>() {
                let rel = net.name().strip_prefix('_').unwrap_or(net.name());
                let inferred = if rel.is_empty() {
                    variable_name.to_owned()
                } else {
                    format!("{variable_name}_{rel}")
                };
                net.infer_assignment_name(&inferred, eval)?;
            } else if let Some(interface) = field_value.downcast_ref::<InterfaceValue<'v>>() {
                interface.export_as_inner(variable_name, eval)?;
            }
        }
        Ok(())
    }
}

impl<'v> std::fmt::Display for InterfaceValue<'v> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut items: Vec<_> = self.fields.iter().collect();
        items.sort_by_key(|(k, _)| *k);
        let type_name = self
            .factory
            .downcast_ref::<InterfaceFactory>()
            .and_then(|factory| factory.interface_type_data.get())
            .map_or("<Unknown>", |d| d.name.as_str());
        write!(f, "{type_name}(")?;
        for (i, (k, v)) in items.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{k}={v}")?;
        }
        write!(f, ")")
    }
}

#[starlark_module]
pub(crate) fn interface_globals(builder: &mut GlobalsBuilder) {
    fn interface<'v>(
        #[starlark(kwargs)] kwargs: StarlarkDict<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let mut fields = SmallMap::with_capacity(kwargs.len());
        let mut post_init_fn = None;
        let ctx = eval.context_value();
        let mut has_nets = ctx.is_some_and(|c| !c.module().introduced_nets().is_empty());

        for (name_val, v) in kwargs.entries() {
            let name = name_val
                .unpack_str()
                .ok_or_else(|| anyhow::anyhow!("Interface kwargs keys must be strings"))?;
            match name {
                "__post_init__" => post_init_fn = Some(v),
                "name" => anyhow::bail!(
                    "Field name 'name' is reserved (conflicts with implicit name parameter)"
                ),
                _ => {
                    let type_str = v.get_type();
                    if matches!(type_str, "NetType" | "Net" | "InterfaceValue" | "field")
                        || v.downcast_ref::<InterfaceFactory<'v>>().is_some()
                    {
                        if has_nets && let Some(ctx) = ctx {
                            unregister_template_owned_nets(v, ctx);
                            has_nets = !ctx.module().introduced_nets().is_empty();
                        }
                        fields.insert(name.to_owned(), v);
                    } else {
                        anyhow::bail!(
                            "Interface field `{name}` must be Net type, Net instance, Interface type, Interface instance, or  field() specification, got `{type_str}`"
                        );
                    }
                }
            }
        }

        let call_site = eval.call_stack_top_location().map(|loc| {
            (
                loc.filename().to_owned(),
                loc.span.begin().get(),
                loc.span.end().get(),
            )
        });
        let mut field_names: Vec<&str> = fields.keys().map(String::as_str).collect();
        field_names.sort();
        let id =
            TypeInstanceId::from_identity(PcbTypeIdDomain::Interface, &(call_site, field_names));

        Ok(eval
            .heap()
            .alloc(InterfaceFactory {
                id,
                interface_type_data: OnceLock::new(),
                fields,
                post_init_fn,
            })
            .to_value())
    }
}

pub(crate) fn instantiate_interface<'v>(
    spec: Value<'v>,
    prefix: &InstancePrefix,
    should_register: bool,
    heap: Heap<'v>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> starlark::Result<Value<'v>> {
    if let Some(factory) = spec.downcast_ref::<InterfaceFactory<'v>>() {
        create_interface_instance(
            factory,
            spec,
            SmallMap::new(),
            prefix,
            should_register,
            heap,
            eval,
        )
    } else if spec.downcast_ref::<InterfaceValue<'v>>().is_some() {
        clone_interface_inner(
            spec,
            prefix,
            should_register,
            &mut HashMap::new(),
            heap,
            eval,
        )
    } else {
        Err(anyhow::anyhow!(
            "internal error: unexpected value type in instantiate_interface: {} (expected InterfaceFactory or InterfaceValue)",
            spec.get_type()
        )
        .into())
    }
}

#[cfg(test)]
mod tests {
    use starlark::assert::Assert;
    use starlark::environment::GlobalsBuilder;

    use crate::lang::builtin::builtin_globals;
    use crate::lang::interface::interface_globals;

    fn setup_assert<'a>() -> Assert<'a> {
        let mut a = Assert::new();
        a.globals_add(|builder: &mut GlobalsBuilder| {
            builtin_globals(builder);
            interface_globals(builder);
        });
        a
    }

    #[test]
    fn interface_type_matches_instance() {
        let a = setup_assert();

        // `eval_type(Power)` should match an instance returned by `Power()`.
        a.is_true(
            r#"
Net = builtin.net_type("Net")
Power = interface(vcc = Net)
instance = Power()

eval_type(Power).matches(instance)
"#,
        );
    }

    #[test]
    fn interface_name_captured() {
        let a = setup_assert();

        // When assigned to a global, the interface should display its name
        a.pass(
            r#"
Net = builtin.net_type("Net")
Power = interface(vcc = Net, gnd = Net)
assert_eq(str(Power), "Power")
"#,
        );
    }

    #[test]
    fn interface_dir_attr() {
        let a = setup_assert();

        // Test dir() on interface type
        a.pass(
            r#"
Net = builtin.net_type("Net")
Power = interface(vcc = Net, gnd = Net)
attrs = dir(Power)
assert_eq(sorted(attrs), ["gnd", "vcc"])
"#,
        );

        // Test dir() on interface instance
        a.pass(
            r#"
Net = builtin.net_type("Net")
Power = interface(vcc = Net, gnd = Net)
power_instance = Power()
attrs = dir(power_instance)
assert_eq(sorted(attrs), ["gnd", "vcc"])
"#,
        );

        // Test dir() on nested interface
        a.pass(
            r#"
Net = builtin.net_type("Net")
Power = interface(vcc = Net, gnd = Net)
System = interface(power = Power, data = Net)
system_instance = System()
assert_eq(sorted(dir(System)), ["data", "power"])
assert_eq(sorted(dir(system_instance)), ["data", "power"])
assert_eq(sorted(dir(system_instance.power)), ["gnd", "vcc"])
"#,
        );
    }

    #[test]
    fn interface_net_naming_behavior() {
        let a = setup_assert();

        // Test 1: Net type should auto-generate name
        a.pass(
            r#"
Net = builtin.net_type("Net")
Power1 = interface(vcc = Net)
instance1 = Power1()
assert_eq(instance1.vcc.name, "instance1_vcc")
"#,
        );

        // Test 2: Net with explicit name should use that name
        a.pass(
            r#"
Net = builtin.net_type("Net")
Power2 = interface(vcc = Net("MY_VCC"))
instance2 = Power2()
assert_eq(instance2.vcc.name, "instance2_MY_VCC")
"#,
        );

        // Test 3: Net() with no name should generate a name (same as Net type)
        a.pass(
            r#"
Net = builtin.net_type("Net")
Power3 = interface(vcc = Net())
instance3 = Power3()
# We want Net() to behave the same as Net type
assert_eq(instance3.vcc.name, "instance3_vcc")
"#,
        );

        // Test 4: With instance name prefix - always includes field name
        a.pass(
            r#"
Net = builtin.net_type("Net")
Power4 = interface(vcc = Net)
instance4 = Power4("PWR")
assert_eq(instance4.vcc.name, "PWR_vcc")
"#,
        );

        // Test 5: Net() with instance name prefix should also generate a name
        a.pass(
            r#"
Net = builtin.net_type("Net")
Power5 = interface(vcc = Net())
instance5 = Power5("PWR")
# Net() behaves the same as Net type with prefix
assert_eq(instance5.vcc.name, "PWR_vcc")
"#,
        );
    }
}
