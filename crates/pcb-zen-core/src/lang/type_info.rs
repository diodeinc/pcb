use crate::lang::r#enum::EnumType;
use crate::lang::interface::InterfaceFactory;
use crate::lang::io_direction::IoDirection;
use crate::lang::net::{NetType, NetValue};
use serde::{Deserialize, Serialize};
use starlark::values::typing::TypeType;
use starlark::values::{UnpackValue, Value};

/// Structured representation of Starlark types for introspection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TypeInfo {
    String,
    Int,
    Float,
    Bool,
    List {
        element: Box<TypeInfo>,
    },
    Dict {
        key: Box<TypeInfo>,
        value: Box<TypeInfo>,
    },
    Net,
    Enum {
        name: String,
        variants: Vec<String>,
    },
    /// Record containing nets and sub-interfaces.
    Interface {
        name: String,
        pins: Vec<(String, TypeInfo)>,
    },
    Unknown {
        type_name: String,
    },
}

impl TypeInfo {
    pub fn is_io_type(&self) -> bool {
        matches!(self, TypeInfo::Net | TypeInfo::Interface { .. })
    }

    pub fn from_value<'v>(value: Value<'v>) -> Self {
        let type_name = value.get_type();

        if let Some(enum_type) = value.downcast_ref::<EnumType>() {
            return TypeInfo::Enum {
                name: type_name.to_string(),
                variants: enum_type.variants().to_vec(),
            };
        }

        if value.downcast_ref::<NetType>().is_some() || value.downcast_ref::<NetValue>().is_some() {
            return TypeInfo::Net;
        }

        if let Some(iface) = value.downcast_ref::<InterfaceFactory>() {
            let mut pins = Vec::new();
            for (key, val) in iface.iter() {
                pins.push((key.to_string(), Self::from_value(val.to_value())));
            }

            return TypeInfo::Interface {
                name: value.to_string(),
                pins,
            };
        }

        if TypeType::unpack_value_opt(value).is_some() {
            let type_str = value.to_string();
            match type_str.as_str() {
                "str" => return TypeInfo::String,
                "int" => return TypeInfo::Int,
                "float" => return TypeInfo::Float,
                "bool" => return TypeInfo::Bool,
                "list" => {
                    return TypeInfo::List {
                        element: Box::new(TypeInfo::Unknown {
                            type_name: "any".to_string(),
                        }),
                    };
                }
                "dict" => {
                    return TypeInfo::Dict {
                        key: Box::new(TypeInfo::String),
                        value: Box::new(TypeInfo::Unknown {
                            type_name: "any".to_string(),
                        }),
                    };
                }
                _ => {
                    return TypeInfo::Unknown {
                        type_name: type_str,
                    };
                }
            }
        }

        match type_name {
            "type" => {
                let type_str = value.to_string();
                match type_str.as_str() {
                    "str" => TypeInfo::String,
                    "int" => TypeInfo::Int,
                    "float" => TypeInfo::Float,
                    "bool" => TypeInfo::Bool,
                    "list" => TypeInfo::List {
                        element: Box::new(TypeInfo::Unknown {
                            type_name: "any".to_string(),
                        }),
                    },
                    "dict" => TypeInfo::Dict {
                        key: Box::new(TypeInfo::String),
                        value: Box::new(TypeInfo::Unknown {
                            type_name: "any".to_string(),
                        }),
                    },
                    _ => TypeInfo::Unknown {
                        type_name: type_str,
                    },
                }
            }
            _ => TypeInfo::Unknown {
                type_name: type_name.to_string(),
            },
        }
    }
}

/// Parameter information with structured type
#[derive(Clone, Serialize, Deserialize)]
pub struct ParameterInfo {
    pub name: String,
    pub type_info: TypeInfo,
    pub required: bool,
    /// Default value as JSON (uses Starlark's native JSON serialization)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_value: Option<serde_json::Value>,
    /// Human-readable display of the default value (uses Starlark's Display impl)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_display: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_values: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_display: Option<Vec<String>>,
    pub help: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<IoDirection>,
}

impl std::fmt::Debug for ParameterInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("ParameterInfo");
        debug.field("name", &self.name);
        debug.field("type_info", &self.type_info);
        debug.field("required", &self.required);
        debug.field("default_value", &self.default_value);
        debug.field("default_display", &self.default_display);
        if self.allowed_values.is_some() {
            debug.field("allowed_values", &self.allowed_values);
        }
        if self.allowed_display.is_some() {
            debug.field("allowed_display", &self.allowed_display);
        }
        debug.field("help", &self.help);
        if let Some(direction) = &self.direction {
            debug.field("direction", direction);
        }
        debug.finish()
    }
}

impl ParameterInfo {
    pub fn is_config(&self) -> bool {
        !self.type_info.is_io_type()
    }
}
