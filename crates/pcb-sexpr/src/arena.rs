//! Parse S-expressions into nodes in a bump arena.
//!
//! [`Arena::parse`] reads the source in one pass. Each list's children are one
//! slice in the arena, so [`Node::as_list`] returns `&[Node]`. Symbols, plain
//! strings and number text borrow from the source, so only lists and strings
//! with escapes take arena space, and dropping the arena frees everything at
//! once. Use [`Arena`] to read a file; use [`Sexpr`] to build or edit a tree
//! ([`Node::to_sexpr`] converts).

use std::borrow::Cow;
use std::cell::OnceCell;
use std::fmt;

use bumpalo::Bump;

use crate::parser::{self, Number, Sink};
use crate::{ParseError, Sexpr, SexprKind, Span};

/// Memory for parsed nodes. Nodes borrow it and the source.
#[derive(Default)]
pub struct Arena(OnceCell<Bump>);

impl Arena {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse the first top-level node of `source`, like [`crate::parse`].
    pub fn parse<'a>(&'a self, source: &'a str) -> Result<&'a Node<'a>, ParseError> {
        let bump = self
            .0
            .get_or_init(|| Bump::with_capacity(source.len().min(16 * 1024 * 1024)));
        let root = parser::scan(source, &mut Builder(bump), true)?
            .pop()
            .ok_or(ParseError::UnexpectedEof)?;
        Ok(bump.alloc(root))
    }
}

/// One parsed node, borrowed from an [`Arena`] and the source.
#[derive(Clone, Copy)]
pub struct Node<'a> {
    start: u32,
    end: u32,
    kind: Kind<'a>,
}

#[derive(Clone, Copy)]
enum Kind<'a> {
    List(&'a [Node<'a>]),
    /// A bare token (symbol, integer, or float), classified on access so
    /// parsing does not pay for number parsing on untouched nodes.
    Atom(&'a str),
    String(&'a str),
}

/// Context provided while walking an [`Arena`]-parsed tree.
#[derive(Debug, Clone, Copy)]
pub struct NodeWalkCtx<'a> {
    /// Ancestors from root to parent of the current node (root first).
    pub ancestors: &'a [&'a Node<'a>],
    /// Index of this node in its parent list, if it has a parent.
    pub index_in_parent: Option<usize>,
}

impl<'a> NodeWalkCtx<'a> {
    /// Get the parent node (last ancestor).
    #[inline]
    pub fn parent(&self) -> Option<&'a Node<'a>> {
        self.ancestors.last().copied()
    }

    /// Get the grandparent node (second-to-last ancestor).
    #[inline]
    pub fn grandparent(&self) -> Option<&'a Node<'a>> {
        if self.ancestors.len() >= 2 {
            Some(self.ancestors[self.ancestors.len() - 2])
        } else {
            None
        }
    }

    /// Check if parent list has the given tag (first element symbol).
    #[inline]
    pub fn parent_tag(&self) -> Option<&'a str> {
        self.parent()?.as_list()?.first()?.as_sym()
    }

    /// Check if grandparent list has the given tag.
    #[inline]
    pub fn grandparent_tag(&self) -> Option<&'a str> {
        self.grandparent()?.as_list()?.first()?.as_sym()
    }
}

/// A view of a [`Node`], for `match`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NodeKind<'a> {
    Symbol(&'a str),
    String(&'a str),
    Int(i64),
    F64(f64),
    List(&'a [Node<'a>]),
}

impl<'a> Node<'a> {
    /// Byte span of the node in the source.
    #[inline]
    pub fn span(&self) -> Span {
        Span::new(self.start as usize, self.end as usize)
    }

    #[inline]
    pub fn kind(&self) -> NodeKind<'a> {
        match self.kind {
            Kind::List(items) => NodeKind::List(items),
            Kind::String(s) => NodeKind::String(s),
            Kind::Atom(s) => match parser::parse_number(s) {
                None => NodeKind::Symbol(s),
                Some((Number::Int(n), _)) => NodeKind::Int(n),
                Some((Number::F64(f), _)) => NodeKind::F64(f),
            },
        }
    }

    /// The symbol or string text.
    #[inline]
    pub fn as_atom(&self) -> Option<&'a str> {
        match self.kind {
            Kind::String(s) => Some(s),
            Kind::Atom(s) if parser::parse_number(s).is_none() => Some(s),
            _ => None,
        }
    }

    #[inline]
    pub fn as_sym(&self) -> Option<&'a str> {
        match self.kind {
            Kind::Atom(s) if parser::parse_number(s).is_none() => Some(s),
            _ => None,
        }
    }

    #[inline]
    pub fn as_str(&self) -> Option<&'a str> {
        match self.kind {
            Kind::String(s) => Some(s),
            _ => None,
        }
    }

    #[inline]
    pub fn as_int(&self) -> Option<i64> {
        match self.kind {
            Kind::Atom(s) => match parser::parse_number(s) {
                Some((Number::Int(n), _)) => Some(n),
                _ => None,
            },
            _ => None,
        }
    }

    #[inline]
    pub fn as_float(&self) -> Option<f64> {
        match self.kind {
            Kind::Atom(s) => match parser::parse_number(s) {
                Some((Number::F64(f), _)) => Some(f),
                _ => None,
            },
            _ => None,
        }
    }

    #[inline]
    pub fn as_list(&self) -> Option<&'a [Node<'a>]> {
        match self.kind {
            Kind::List(items) => Some(items),
            _ => None,
        }
    }

    /// The atom as written; see [`Sexpr::atom_text`].
    #[inline]
    pub fn atom_text(&self) -> Option<Cow<'a, str>> {
        match self.kind {
            Kind::List(_) => None,
            Kind::Atom(s) | Kind::String(s) => Some(Cow::Borrowed(s)),
        }
    }

    /// The first child list `(name ...)`.
    pub fn find_list(&self, name: &str) -> Option<&'a [Node<'a>]> {
        self.as_list()?.iter().find_map(|item| {
            let items = item.as_list()?;
            (items.first()?.as_sym() == Some(name)).then_some(items)
        })
    }

    /// Coerce a number atom into `f64` (integers or floats).
    #[inline]
    pub(crate) fn as_number_f64(&self) -> Option<f64> {
        match self.kind {
            Kind::Atom(s) => match parser::parse_number(s) {
                Some((Number::F64(f), _)) => Some(f),
                Some((Number::Int(n), _)) => Some(n as f64),
                None => None,
            },
            _ => None,
        }
    }

    /// Depth-first traversal of the tree, visiting every node once.
    pub fn walk<F>(&'a self, mut f: F)
    where
        F: FnMut(&'a Node<'a>, NodeWalkCtx<'_>),
    {
        fn walk_recursive<'a, F>(
            node: &'a Node<'a>,
            stack: &mut Vec<&'a Node<'a>>,
            f: &mut F,
            index_in_parent: Option<usize>,
        ) where
            F: FnMut(&'a Node<'a>, NodeWalkCtx<'_>),
        {
            let ctx = NodeWalkCtx {
                ancestors: stack,
                index_in_parent,
            };
            f(node, ctx);

            if let Kind::List(children) = node.kind {
                stack.push(node);
                for (i, child) in children.iter().enumerate() {
                    walk_recursive(child, stack, f, Some(i));
                }
                stack.pop();
            }
        }

        let mut stack = Vec::with_capacity(16);
        walk_recursive(self, &mut stack, &mut f, None);
    }

    /// Walk all string literals in the tree.
    pub fn walk_strings<F>(&'a self, mut f: F)
    where
        F: FnMut(&'a str, Span, NodeWalkCtx<'_>),
    {
        self.walk(|node, ctx| {
            if let Kind::String(s) = node.kind {
                f(s, node.span(), ctx);
            }
        });
    }

    /// Copy this node into an owned [`Sexpr`] tree.
    pub fn to_sexpr(&self) -> Sexpr {
        match self.kind {
            Kind::List(items) => Sexpr::with_span(
                SexprKind::List(items.iter().map(Node::to_sexpr).collect()),
                self.span(),
            ),
            Kind::String(s) => Sexpr::with_span(SexprKind::String(s.to_owned()), self.span()),
            Kind::Atom(s) => match parser::parse_number(s) {
                None => Sexpr::with_span(SexprKind::Symbol(s.to_owned()), self.span()),
                Some((Number::Int(n), canonical)) => Sexpr {
                    kind: SexprKind::Int(n),
                    span: self.span(),
                    raw_atom: (!canonical).then(|| s.into()),
                },
                Some((Number::F64(f), canonical)) => Sexpr {
                    kind: SexprKind::F64(f),
                    span: self.span(),
                    raw_atom: (!canonical).then(|| s.into()),
                },
            },
        }
    }
}

impl fmt::Debug for Node<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Node")
            .field("kind", &self.kind())
            .field("span", &self.span())
            .finish()
    }
}

impl PartialEq for Node<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.kind() == other.kind()
    }
}

/// Makes [`Node`]s for [`parser::scan`].
struct Builder<'a>(&'a Bump);

impl<'a> Sink<'a> for Builder<'a> {
    type Node = Node<'a>;

    #[inline]
    fn atom(&mut self, start: u32, text: &'a str) -> Node<'a> {
        Node {
            start,
            end: start + text.len() as u32,
            kind: Kind::Atom(text),
        }
    }

    #[inline]
    fn string(&mut self, start: u32, end: u32, text: &'a str, unescaped: Option<&str>) -> Node<'a> {
        let text = unescaped.map_or(text, |text| self.0.alloc_str(text));
        Node {
            start,
            end,
            kind: Kind::String(text),
        }
    }

    #[inline]
    fn list(
        &mut self,
        start: u32,
        end: u32,
        pending: &mut Vec<Node<'a>>,
        first: usize,
    ) -> Node<'a> {
        let items = self.0.alloc_slice_copy(&pending[first..]);
        pending.truncate(first);
        Node {
            start,
            end,
            kind: Kind::List(items),
        }
    }
}
