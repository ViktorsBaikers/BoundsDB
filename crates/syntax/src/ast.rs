//! The syntax tree of every statement form.

use boundsdb_types::{
    AggregateFunction, BinaryOp, DataType, Revision, Span, TransactionId, UnaryOp, Value,
};

/// An identifier, folded to lower case unless it was quoted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Name {
    pub text: String,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
    /// The depth of the tree from this node, at most `MAX_EXPR_DEPTH`.
    pub depth: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExprKind {
    /// `NULL`, a boolean, a number, a string or a hex string.
    Literal(Value),
    Column {
        table: Option<Name>,
        name: Name,
    },
    /// Zero-based, from left to right.
    Parameter(u16),
    Unary {
        op: UnaryOp,
        operand: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Case {
        operand: Option<Box<Expr>>,
        arms: Vec<(Expr, Expr)>,
        otherwise: Option<Box<Expr>>,
    },
    Cast {
        operand: Box<Expr>,
        data_type: DataType,
    },
    Coalesce(Vec<Expr>),
    NullIf(Box<Expr>, Box<Expr>),
    In {
        negated: bool,
        operand: Box<Expr>,
        items: Vec<Expr>,
    },
    IsNull {
        negated: bool,
        operand: Box<Expr>,
    },
    Between {
        negated: bool,
        operand: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
    },
    /// `argument` is `None` for `COUNT(*)`.
    Aggregate {
        function: AggregateFunction,
        argument: Option<Box<Expr>>,
    },
}

impl Expr {
    /// The direct operands.
    pub fn children(&self) -> Vec<&Expr> {
        match &self.kind {
            ExprKind::Literal(_) | ExprKind::Column { .. } | ExprKind::Parameter(_) => Vec::new(),
            ExprKind::Unary { operand, .. }
            | ExprKind::Cast { operand, .. }
            | ExprKind::IsNull { operand, .. } => vec![operand],
            ExprKind::Binary { left, right, .. } | ExprKind::NullIf(left, right) => {
                vec![left, right]
            }
            ExprKind::Case {
                operand,
                arms,
                otherwise,
            } => {
                let arms = arms.iter().flat_map(|(when, then)| [when, then]);
                let operand = operand.as_deref().into_iter();
                operand.chain(arms).chain(otherwise.as_deref()).collect()
            }
            ExprKind::Coalesce(items) => items.iter().collect(),
            ExprKind::In { operand, items, .. } => {
                std::iter::once(&**operand).chain(items).collect()
            }
            ExprKind::Between {
                operand, low, high, ..
            } => vec![operand, low, high],
            ExprKind::Aggregate { argument, .. } => argument.as_deref().into_iter().collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    pub name: Name,
    pub data_type: DataType,
    pub not_null: bool,
    pub default: Option<Expr>,
}

/// `PRIMARY KEY` or `UNIQUE`, on one column or several.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyDef {
    pub primary: bool,
    pub columns: Vec<Name>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateTable {
    pub name: Name,
    pub columns: Vec<ColumnDef>,
    /// In declared order.
    pub keys: Vec<KeyDef>,
    /// Column and table checks in declared order.
    pub checks: Vec<Expr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectItem {
    Wildcard(Span),
    Expr { expr: Expr, alias: Option<Name> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderItem {
    pub expr: Expr,
    pub descending: bool,
    /// `None` when not stated; nulls then sort last.
    pub nulls_first: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Select {
    pub items: Vec<SelectItem>,
    pub from: Name,
    pub alias: Option<Name>,
    pub filter: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub order_by: Vec<OrderItem>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Insert {
    pub table: Name,
    /// Empty when no column list was written.
    pub columns: Vec<Name>,
    pub rows: Vec<Vec<Expr>>,
    /// One for each row, from `(` to `)`.
    pub row_spans: Vec<Span>,
    /// The query of `INSERT ... SELECT`, in place of rows.
    pub query: Option<Box<Select>>,
    pub conflict: Option<Conflict>,
}

/// `ON CONFLICT (columns) DO UPDATE SET ...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub target: Vec<Name>,
    pub assignments: Vec<(Name, Expr)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub table: Name,
    pub assignments: Vec<(Name, Expr)>,
    pub filter: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delete {
    pub table: Name,
    pub filter: Option<Expr>,
}

/// What `ALTER COLUMN` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnAction {
    SetNotNull,
    SetDefault(Expr),
    DropDefault,
    SetType(DataType),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Statement {
    CreateTable(CreateTable),
    DropTable {
        table: Name,
    },
    RenameTable {
        table: Name,
        to: Name,
    },
    RenameColumn {
        table: Name,
        column: Name,
        to: Name,
    },
    DropColumn {
        table: Name,
        column: Name,
    },
    ShowTables,
    Describe {
        table: Name,
    },
    Explain(Box<Select>),
    Select(Box<Select>),
    Insert(Insert),
    Update(Update),
    Delete(Delete),
    AddColumn {
        table: Name,
        column: ColumnDef,
    },
    AlterColumn {
        table: Name,
        column: Name,
        action: ColumnAction,
    },
    CreateIndex {
        unique: bool,
        name: Name,
        table: Name,
        columns: Vec<Name>,
    },
    DropIndex {
        name: Name,
    },
    CreateView {
        name: Name,
        query: Box<Select>,
        text: String,
    },
    DropView {
        name: Name,
    },
    ShowSnapshots {
        limit: Option<Expr>,
        offset: Option<Expr>,
    },
    Begin {
        id: Option<TransactionId>,
    },
    BeginAt {
        revision: Revision,
    },
    Commit,
    Rollback,
}
