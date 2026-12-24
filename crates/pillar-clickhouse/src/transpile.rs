use std::collections::HashMap;

use pillar_core::{
    ast::{
        AggregateFn, AggregateFunction, AlterTableStatement, BinaryOperator, ColumnDefinition,
        ColumnType, CompoundSelect, CountArg, CreateMaterializedViewStatement,
        CreateTableStatement, CreateViewStatement, Cte, DeleteStatement, DropTableStatement,
        DropViewStatement, Expression, FrameBound, FrameUnit, FromSource, InsertBody,
        InsertStatement, IntervalUnit, JoinType, NullsOrder, OrderDirection, Projection,
        SelectStatement, SetOperator, Statement, TtlClause, UpdateStatement, WindowFunc,
        WindowFunction, WindowSpec,
    },
    condition::{ComparisonOp, ConditionExpression},
    dialect::PreparedStatement,
    errors::Error,
    value::{ToSql, Value},
};

pub struct Transpiler {
    params: Vec<Value>,
    count: usize,
}

impl Transpiler {
    pub fn new() -> Self {
        Self { params: Vec::new(), count: 0 }
    }

    fn value_to_sql(&self, value: &Value) -> String {
        match value {
            #[cfg(feature = "chrono")]
            Value::DateTime(dt) => format!("'{}'", dt.format("%Y-%m-%d %H:%M:%S%.9f")),
            other => other.to_sql(),
        }
    }

    fn placeholder(&mut self, value: Value, inline: bool) -> String {
        if inline {
            return self.value_to_sql(&value);
        }
        self.params.push(value);
        self.count += 1;
        "?".to_string()
    }

    fn from_source(&mut self, src: &FromSource, inline: bool) -> Result<String, Error> {
        match src {
            FromSource::Table(t) => Ok(match &t.alias {
                Some(alias) => format!("{} AS {}", t.name, alias),
                None => t.name.clone(),
            }),
            FromSource::Subquery { query, alias } => {
                let inner = self.select(query, inline)?;
                Ok(format!("({inner}) AS {alias}"))
            }
        }
    }

    fn cte_clause(&mut self, ctes: &[Cte], inline: bool) -> Result<String, Error> {
        if ctes.is_empty() {
            return Ok(String::new());
        }

        let has_recursive = ctes.iter().any(|c| c.recursive);
        let prefix = if has_recursive {
            "WITH RECURSIVE "
        } else {
            "WITH "
        };

        let rendered = ctes
            .iter()
            .map(|cte| {
                let cols = if cte.columns.is_empty() {
                    String::new()
                } else {
                    format!(
                        " ({})",
                        cte.columns
                            .iter()
                            .map(|c| c.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", "),
                    )
                };
                let query = self.select(&cte.query, inline)?;
                Ok(format!("{}{cols} AS ({query})", cte.name))
            })
            .collect::<Result<Vec<_>, Error>>()?;

        Ok(format!("{prefix}{} ", rendered.join(", ")))
    }

    fn select(&mut self, stmt: &SelectStatement, inline: bool) -> Result<String, Error> {
        let with = self.cte_clause(&stmt.with, inline)?;
        let from = self.from_source(&stmt.from, inline)?;

        let mut sql = format!(
            "{}{} {} FROM {}",
            with,
            if stmt.distinct {
                "SELECT DISTINCT"
            } else {
                "SELECT"
            },
            stmt.projections
                .iter()
                .map(|p| self.projection(p, inline))
                .collect::<Vec<_>>()
                .join(", "),
            from,
        );

        for join in &stmt.joins {
            sql.push_str(&format!(
                " {} {} ON {}",
                match join.join_type {
                    JoinType::Inner => "INNER JOIN",
                    JoinType::Left => "LEFT JOIN",
                    JoinType::Right => "RIGHT JOIN",
                    JoinType::Full => "FULL JOIN",
                    JoinType::Cross => "CROSS JOIN",
                },
                match &join.table.alias {
                    Some(alias) => format!("{} AS {}", join.table.name, alias),
                    None => join.table.name.clone(),
                },
                self.condition(&join.on, inline),
            ));
        }

        if let Some(where_clause) = &stmt.where_clause {
            sql.push_str(&format!(" WHERE {}", self.condition(where_clause, inline)));
        }

        if !stmt.group_by.is_empty() {
            sql.push_str(&format!(
                " GROUP BY {}",
                stmt.group_by
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            ));
        }

        if let Some(having) = &stmt.having {
            sql.push_str(&format!(" HAVING {}", self.condition(having, inline)));
        }

        if !stmt.order_by.is_empty() {
            sql.push_str(&format!(
                " ORDER BY {}",
                stmt.order_by
                    .iter()
                    .map(|o| format!(
                        "{} {}{}",
                        o.column.name,
                        match o.direction {
                            OrderDirection::Asc => "ASC",
                            OrderDirection::Desc => "DESC",
                        },
                        match &o.nulls {
                            Some(NullsOrder::First) => " NULLS FIRST",
                            Some(NullsOrder::Last) => " NULLS LAST",
                            None => "",
                        },
                    ))
                    .collect::<Vec<_>>()
                    .join(", "),
            ));
        }

        if let Some(limit) = stmt.limit {
            sql.push_str(&format!(" LIMIT {limit}"));
        }

        if let Some(offset) = stmt.offset {
            sql.push_str(&format!(" OFFSET {offset}"));
        }

        Ok(sql)
    }

    fn insert(&mut self, stmt: &InsertStatement) -> Result<String, Error> {
        let cols = stmt
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        let body = match &stmt.body {
            InsertBody::Values(rows) => {
                if rows.is_empty() {
                    return Err(Error::invalid_query("INSERT statement has no rows"));
                }

                let col_count = stmt.columns.len();

                for (i, row) in rows.iter().enumerate() {
                    if row.len() != col_count {
                        return Err(Error::invalid_query(format!(
                            "row {i} has {} values but {col_count} columns were specified",
                            row.len(),
                        )));
                    }
                }

                format!(
                    "VALUES {}",
                    rows.iter()
                        .map(|row| format!(
                            "({})",
                            row.iter()
                                .map(|v| self.placeholder(v.clone(), false))
                                .collect::<Vec<_>>()
                                .join(", "),
                        ))
                        .collect::<Vec<_>>()
                        .join(", "),
                )
            }

            InsertBody::Select(query) => self.select(query, false)?,
        };

        if cols.is_empty() {
            Ok(format!("INSERT INTO {} {body}", stmt.table.name))
        } else {
            Ok(format!("INSERT INTO {} ({cols}) {body}", stmt.table.name))
        }
    }

    fn update(&mut self, stmt: &UpdateStatement) -> Result<String, Error> {
        if stmt.set.is_empty() {
            return Err(Error::invalid_query("UPDATE statement has no SET clauses"));
        }

        let mut sql = format!(
            "ALTER TABLE {} UPDATE {}",
            stmt.table.name,
            stmt.set
                .iter()
                .map(|(col, val)| format!(
                    "{} = {}",
                    col.name,
                    self.placeholder(val.clone(), false)
                ))
                .collect::<Vec<_>>()
                .join(", "),
        );

        if let Some(where_clause) = &stmt.where_clause {
            sql.push_str(&format!(" WHERE {}", self.condition(where_clause, false)));
        }

        Ok(sql)
    }

    fn delete(&mut self, stmt: &DeleteStatement) -> Result<String, Error> {
        let mut sql = format!("ALTER TABLE {} DELETE", stmt.table.name);

        if let Some(where_clause) = &stmt.where_clause {
            sql.push_str(&format!(" WHERE {}", self.condition(where_clause, false)));
        } else {
            sql.push_str(" WHERE 1");
        }

        Ok(sql)
    }

    fn compound(&mut self, stmt: &CompoundSelect) -> Result<String, Error> {
        let left = self.select(&stmt.left, false)?;
        let right = self.select(&stmt.right, false)?;
        let op = match stmt.operator {
            SetOperator::UnionAll => "UNION ALL",
            SetOperator::Union => "UNION",
            SetOperator::Intersect => "INTERSECT",
            SetOperator::Except => "EXCEPT",
        };
        Ok(format!("({left}) {op} ({right})"))
    }

    fn storage_definition(
        &self,
        options: &HashMap<String, String>,
        ttl: Option<&TtlClause>,
    ) -> String {
        let clause = |keyword: &str, key: &str| {
            options
                .get(key)
                .map(|value| format!(" {keyword} {value}"))
        };

        [
            clause("ENGINE =", "engine"),
            clause("ORDER BY", "order_by"),
            clause("PARTITION BY", "partition_by"),
            clause("PRIMARY KEY", "primary_key"),
            ttl.map(|ttl| {
                format!(
                    " TTL {} + INTERVAL {} {}",
                    ttl.column.name,
                    ttl.interval.value,
                    self.interval_unit(&ttl.interval.unit),
                )
            }),
            clause("SETTINGS", "settings"),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    fn create_table(&mut self, stmt: &CreateTableStatement) -> Result<String, Error> {
        Ok(format!(
            "CREATE TABLE{} {} ({}){}",
            if stmt.if_not_exists {
                " IF NOT EXISTS"
            } else {
                ""
            },
            stmt.name,
            stmt.columns
                .iter()
                .map(|col| self.column_definition(col))
                .collect::<Vec<_>>()
                .join(", "),
            self.storage_definition(&stmt.options, stmt.ttl.as_ref()),
        ))
    }

    fn interval_unit(&self, unit: &IntervalUnit) -> &'static str {
        match unit {
            IntervalUnit::Second => "SECOND",
            IntervalUnit::Minute => "MINUTE",
            IntervalUnit::Hour => "HOUR",
            IntervalUnit::Day => "DAY",
            IntervalUnit::Week => "WEEK",
            IntervalUnit::Month => "MONTH",
            IntervalUnit::Year => "YEAR",
        }
    }

    fn alter_table(&mut self, stmt: &AlterTableStatement) -> Result<String, Error> {
        let parts = stmt
            .add_columns
            .iter()
            .map(|col| format!("ADD COLUMN {}", self.column_definition(col)))
            .chain(
                stmt.drop_columns
                    .iter()
                    .map(|col| format!("DROP COLUMN {}", col.name)),
            )
            .collect::<Vec<_>>();

        if parts.is_empty() && stmt.ttl.is_none() {
            return Err(Error::invalid_query("ALTER TABLE statement has no operations"));
        }

        let mut sql = format!("ALTER TABLE {} {}", stmt.name, parts.join(", "));

        if let Some(ttl) = &stmt.ttl {
            if !parts.is_empty() {
                sql.push(',');
            }
            sql.push_str(&format!(
                " MODIFY TTL {} + INTERVAL {} {}",
                ttl.column.name,
                ttl.interval.value,
                self.interval_unit(&ttl.interval.unit)
            ));
        }

        Ok(sql)
    }

    fn drop_table(&mut self, stmt: &DropTableStatement) -> Result<String, Error> {
        Ok(format!(
            "DROP TABLE{} {}",
            if stmt.if_exists { " IF EXISTS" } else { "" },
            stmt.name,
        ))
    }

    fn create_view(&mut self, stmt: &CreateViewStatement) -> Result<String, Error> {
        Ok(format!(
            "CREATE{} VIEW{} {} AS {}",
            if stmt.or_replace { " OR REPLACE" } else { "" },
            if stmt.if_not_exists {
                " IF NOT EXISTS"
            } else {
                ""
            },
            stmt.name,
            self.select(&stmt.query, true)?,
        ))
    }

    fn create_materialized_view(
        &mut self,
        stmt: &CreateMaterializedViewStatement,
    ) -> Result<String, Error> {
        let mut sql = format!(
            "CREATE{} MATERIALIZED VIEW{} {}",
            if stmt.or_replace { " OR REPLACE" } else { "" },
            if stmt.if_not_exists {
                " IF NOT EXISTS"
            } else {
                ""
            },
            stmt.name,
        );

        if let Some(to_table) = &stmt.to_table {
            sql.push_str(&format!(" TO {to_table}"));
        } else {
            sql.push_str(&self.storage_definition(&stmt.options, None));
        }

        if stmt
            .options
            .get("populate")
            .map(String::as_str)
            == Some("true")
        {
            sql.push_str(" POPULATE");
        }

        sql.push_str(&format!(" AS {}", self.select(&stmt.query, true)?));

        Ok(sql)
    }

    fn drop_view(&mut self, stmt: &DropViewStatement) -> Result<String, Error> {
        Ok(format!(
            "DROP {}{} {}",
            if stmt.materialized { "TABLE" } else { "VIEW" },
            if stmt.if_exists { " IF EXISTS" } else { "" },
            stmt.name,
        ))
    }

    fn column_type(&self, col_type: &ColumnType) -> String {
        match col_type {
            ColumnType::Boolean => "Bool".to_string(),
            ColumnType::Int8 => "Int8".to_string(),
            ColumnType::Int16 => "Int16".to_string(),
            ColumnType::Int32 => "Int32".to_string(),
            ColumnType::Int64 => "Int64".to_string(),
            ColumnType::UInt8 => "UInt8".to_string(),
            ColumnType::UInt16 => "UInt16".to_string(),
            ColumnType::UInt32 => "UInt32".to_string(),
            ColumnType::UInt64 => "UInt64".to_string(),
            ColumnType::Float32 => "Float32".to_string(),
            ColumnType::Float64 => "Float64".to_string(),
            ColumnType::String => "String".to_string(),
            ColumnType::Binary => "String".to_string(),
            ColumnType::List(inner) => format!("Array({})", self.column_type(inner)),
            ColumnType::Map(k, v) => {
                format!("Map({}, {})", self.column_type(k), self.column_type(v))
            }
            #[cfg(feature = "chrono")]
            ColumnType::Date => "Date".to_string(),
            #[cfg(feature = "chrono")]
            ColumnType::Time => "String".to_string(),
            #[cfg(feature = "chrono")]
            ColumnType::DateTime => "DateTime64(9)".to_string(),
            #[cfg(feature = "uuid")]
            ColumnType::Uuid => "UUID".to_string(),
            ColumnType::DateTime64 { precision } => format!("DateTime64({precision})"),
            ColumnType::LowCardinalityString => "LowCardinality(String)".to_string(),
            ColumnType::FixedString(n) => format!("FixedString({n})"),
            ColumnType::AggregateState(state) => {
                let fn_name = match &state.function {
                    AggregateFn::Count => "count".to_string(),
                    AggregateFn::Sum => "sum".to_string(),
                    AggregateFn::Avg => "avg".to_string(),
                    AggregateFn::Min => "min".to_string(),
                    AggregateFn::Max => "max".to_string(),
                    AggregateFn::Uniq => "uniq".to_string(),
                    AggregateFn::Quantile(level) => format!("quantile({level})"),
                    AggregateFn::TopK(k) => format!("topK({k})"),
                    AggregateFn::Histogram(bins) => format!("histogram({bins})"),
                    AggregateFn::Custom(name) => name.clone(),
                };
                let arg_types = state
                    .arg_types
                    .iter()
                    .map(|t| self.column_type(t))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("AggregateFunction({fn_name}, {arg_types})")
            }
            ColumnType::Nullable(inner) => format!("Nullable({})", self.column_type(inner)),
            ColumnType::Custom(s) => s.clone(),
        }
    }

    fn column_definition(&self, col: &ColumnDefinition) -> String {
        let type_str = if col.nullable {
            format!("Nullable({})", self.column_type(&col.data_type))
        } else {
            self.column_type(&col.data_type)
        };

        format!(
            "{} {}{}{}",
            col.name,
            type_str,
            if col.primary_key { " PRIMARY KEY" } else { "" },
            match &col.default {
                Some(val) => format!(" DEFAULT {val}"),
                None => String::new(),
            },
        )
    }

    fn projection(&mut self, proj: &Projection, inline: bool) -> String {
        match proj {
            Projection::All => "*".to_string(),
            Projection::Column(col) => col.name.clone(),
            Projection::ColumnAlias(col, alias) => format!("{} AS {alias}", col.name),
            Projection::Aggregate(agg) => self.aggregate(agg),
            Projection::Expression(expr) => self.expression(expr, inline),
            Projection::Aliased(inner, alias) => {
                format!("{} AS {alias}", self.projection(inner, inline))
            }
        }
    }

    fn expression(&mut self, expr: &Expression, inline: bool) -> String {
        match expr {
            Expression::Value(val) => self.placeholder(val.clone(), inline),

            Expression::Column(col) => col.name.clone(),

            Expression::BinaryOp { left, op, right } => format!(
                "({} {} {})",
                self.expression(left, inline),
                match op {
                    BinaryOperator::Add => "+",
                    BinaryOperator::Subtract => "-",
                    BinaryOperator::Multiply => "*",
                    BinaryOperator::Divide => "/",
                    BinaryOperator::Modulo => "%",
                    BinaryOperator::Concat => "||",
                },
                self.expression(right, inline),
            ),

            Expression::Function { name, args } => format!(
                "{name}({})",
                args.iter()
                    .map(|a| self.expression(a, inline))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),

            Expression::Aggregate(agg) => self.aggregate(agg),

            Expression::Case { operand, when_then, else_result } => format!(
                "CASE{} {} {} END",
                operand
                    .as_ref()
                    .map(|e| format!(" {}", self.expression(e, inline)))
                    .unwrap_or_default(),
                when_then
                    .iter()
                    .map(|(when, then)| format!(
                        "WHEN {} THEN {}",
                        self.expression(when, inline),
                        self.expression(then, inline),
                    ))
                    .collect::<Vec<_>>()
                    .join(" "),
                else_result
                    .as_ref()
                    .map(|e| format!("ELSE {}", self.expression(e, inline)))
                    .unwrap_or_default(),
            ),

            Expression::Cast { expr, to } => {
                format!("CAST({} AS {})", self.expression(expr, inline), self.column_type(to))
            }

            Expression::Window(wf) => self.window_function(wf, inline),

            Expression::Subquery(query) => self
                .select(query, inline)
                .unwrap_or_else(|_| "NULL".to_string()),

            Expression::Interval(i) => {
                format!("INTERVAL {} {}", i.value, self.interval_unit(&i.unit),)
            }

            Expression::TimeBucket { interval, column } => format!(
                "toDateTime64(toStartOfInterval({}, INTERVAL {} {}), 0)",
                column.name,
                interval.value,
                self.interval_unit(&interval.unit),
            ),
        }
    }

    fn window_function(&mut self, wf: &WindowFunction, inline: bool) -> String {
        format!("{} OVER ({})", self.window_func(&wf.func), self.window_spec(&wf.over, inline))
    }

    fn window_func(&self, func: &WindowFunc) -> String {
        match func {
            WindowFunc::RowNumber => "row_number()".to_string(),
            WindowFunc::Rank => "rank()".to_string(),
            WindowFunc::DenseRank => "dense_rank()".to_string(),
            WindowFunc::PercentRank => "percent_rank()".to_string(),
            WindowFunc::CumeDist => "cume_dist()".to_string(),
            WindowFunc::Ntile(n) => format!("ntile({n})"),
            WindowFunc::FirstValue(col) => format!("first_value({})", col.name),
            WindowFunc::LastValue(col) => format!("last_value({})", col.name),
            WindowFunc::NthValue { column, n } => format!("nth_value({}, {n})", column.name),
            WindowFunc::Lag { column, offset, default } => match (offset, default) {
                (None, None) => format!("lagInFrame({})", column.name),
                (Some(o), None) => format!("lagInFrame({}, {o})", column.name),
                (Some(o), Some(d)) => format!("lagInFrame({}, {o}, {})", column.name, d.to_sql()),
                (None, Some(d)) => format!("lagInFrame({}, 1, {})", column.name, d.to_sql()),
            },
            WindowFunc::Lead { column, offset, default } => match (offset, default) {
                (None, None) => format!("leadInFrame({})", column.name),
                (Some(o), None) => format!("leadInFrame({}, {o})", column.name),
                (Some(o), Some(d)) => format!("leadInFrame({}, {o}, {})", column.name, d.to_sql()),
                (None, Some(d)) => format!("leadInFrame({}, 1, {})", column.name, d.to_sql()),
            },
        }
    }

    fn window_spec(&mut self, spec: &WindowSpec, inline: bool) -> String {
        let mut parts = Vec::new();

        if !spec.partition_by.is_empty() {
            parts.push(format!(
                "PARTITION BY {}",
                spec.partition_by
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            ));
        }

        if !spec.order_by.is_empty() {
            parts.push(format!(
                "ORDER BY {}",
                spec.order_by
                    .iter()
                    .map(|o| format!(
                        "{} {}{}",
                        o.column.name,
                        match o.direction {
                            OrderDirection::Asc => "ASC",
                            OrderDirection::Desc => "DESC",
                        },
                        match &o.nulls {
                            Some(NullsOrder::First) => " NULLS FIRST",
                            Some(NullsOrder::Last) => " NULLS LAST",
                            None => "",
                        },
                    ))
                    .collect::<Vec<_>>()
                    .join(", "),
            ));
        }

        if let Some(frame) = &spec.frame {
            let unit = match frame.unit {
                FrameUnit::Rows => "ROWS",
                FrameUnit::Range => "RANGE",
                FrameUnit::Groups => "GROUPS",
            };
            let frame_sql = match &frame.end {
                None => format!("{unit} {}", self.frame_bound(&frame.start)),
                Some(end) => format!(
                    "{unit} BETWEEN {} AND {}",
                    self.frame_bound(&frame.start),
                    self.frame_bound(end),
                ),
            };
            parts.push(frame_sql);
        }

        let _ = inline;
        parts.join(" ")
    }

    fn frame_bound(&self, bound: &FrameBound) -> String {
        match bound {
            FrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".to_string(),
            FrameBound::Preceding(n) => format!("{n} PRECEDING"),
            FrameBound::CurrentRow => "CURRENT ROW".to_string(),
            FrameBound::Following(n) => format!("{n} FOLLOWING"),
            FrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".to_string(),
        }
    }

    fn aggregate(&self, agg: &AggregateFunction) -> String {
        match agg {
            AggregateFunction::Count(CountArg::All) => "count(*)".to_string(),
            AggregateFunction::Count(CountArg::Column(col)) => format!("count({})", col.name),
            AggregateFunction::Count(CountArg::Distinct(col)) => {
                format!("count(DISTINCT {})", col.name)
            }
            AggregateFunction::Sum(col) => format!("sum({})", col.name),
            AggregateFunction::Avg(col) => format!("avg({})", col.name),
            AggregateFunction::Min(col) => format!("min({})", col.name),
            AggregateFunction::Max(col) => format!("max({})", col.name),
            AggregateFunction::ApproxCountDistinct(col) => format!("uniqHLL12({})", col.name),
            AggregateFunction::Uniq(col) => format!("uniq({})", col.name),
            AggregateFunction::Quantile { level, column } => {
                format!("quantile({level})({})", column.name)
            }
            AggregateFunction::TopK { k, column } => format!("topK({k})({})", column.name),
            AggregateFunction::Histogram { bins, column } => {
                format!("histogram({bins})({})", column.name)
            }
            AggregateFunction::State(inner) => {
                let base = self.aggregate(inner);
                let paren = base.find('(').unwrap_or(base.len());
                format!("{}State{}", &base[..paren], &base[paren..])
            }
            AggregateFunction::Merge(inner) => {
                let base = self.aggregate(inner);
                let paren = base.find('(').unwrap_or(base.len());
                format!("{}Merge{}", &base[..paren], &base[paren..])
            }
        }
    }

    pub fn transpile(&mut self, statement: &Statement) -> Result<String, Error> {
        match statement {
            Statement::Select(s) => self.select(s, false),
            Statement::Insert(s) => self.insert(s),
            Statement::Update(s) => self.update(s),
            Statement::Delete(s) => self.delete(s),
            Statement::CreateTable(s) => self.create_table(s),
            Statement::AlterTable(s) => self.alter_table(s),
            Statement::DropTable(s) => self.drop_table(s),
            Statement::TableExists(name) => Ok(format!(
                "SELECT count(*) FROM system.tables WHERE database = currentDatabase() AND name = '{name}'"
            )),
            Statement::CreateView(s) => self.create_view(s),
            Statement::CreateMaterializedView(s) => self.create_materialized_view(s),
            Statement::DropView(s) => self.drop_view(s),
            Statement::Compound(s) => self.compound(s),
            Statement::Raw(sql, params) => {
                self.params
                    .extend(params.iter().cloned());
                Ok(sql.clone())
            }
        }
    }

    pub fn finish(self, sql: String) -> PreparedStatement {
        PreparedStatement { sql, params: self.params }
    }

    pub fn condition(&mut self, expr: &ConditionExpression, inline: bool) -> String {
        match expr {
            ConditionExpression::Eq(col, val) => {
                format!("{} = {}", col.name, self.placeholder(val.clone(), inline))
            }
            ConditionExpression::Ne(col, val) => {
                format!("{} != {}", col.name, self.placeholder(val.clone(), inline))
            }
            ConditionExpression::Gt(col, val) => {
                format!("{} > {}", col.name, self.placeholder(val.clone(), inline))
            }
            ConditionExpression::Gte(col, val) => {
                format!("{} >= {}", col.name, self.placeholder(val.clone(), inline))
            }
            ConditionExpression::Lt(col, val) => {
                format!("{} < {}", col.name, self.placeholder(val.clone(), inline))
            }
            ConditionExpression::Lte(col, val) => {
                format!("{} <= {}", col.name, self.placeholder(val.clone(), inline))
            }

            ConditionExpression::In(col, vals) => format!(
                "{} IN ({})",
                col.name,
                vals.iter()
                    .map(|v| self.placeholder(v.clone(), inline))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),

            ConditionExpression::NotIn(col, vals) => format!(
                "{} NOT IN ({})",
                col.name,
                vals.iter()
                    .map(|v| self.placeholder(v.clone(), inline))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),

            ConditionExpression::IsNull(col) => format!("{} IS NULL", col.name),
            ConditionExpression::IsNotNull(col) => format!("{} IS NOT NULL", col.name),

            ConditionExpression::Like(col, pattern) => {
                format!(
                    "{} LIKE {}",
                    col.name,
                    self.placeholder(Value::String(pattern.clone()), inline)
                )
            }

            ConditionExpression::NotLike(col, pattern) => {
                format!(
                    "{} NOT LIKE {}",
                    col.name,
                    self.placeholder(Value::String(pattern.clone()), inline)
                )
            }

            ConditionExpression::Between(col, low, high) => format!(
                "{} BETWEEN {} AND {}",
                col.name,
                self.placeholder(low.clone(), inline),
                self.placeholder(high.clone(), inline),
            ),

            ConditionExpression::NotBetween(col, low, high) => format!(
                "{} NOT BETWEEN {} AND {}",
                col.name,
                self.placeholder(low.clone(), inline),
                self.placeholder(high.clone(), inline),
            ),

            ConditionExpression::And(left, right) => {
                format!("({} AND {})", self.condition(left, inline), self.condition(right, inline))
            }

            ConditionExpression::Or(left, right) => {
                format!("({} OR {})", self.condition(left, inline), self.condition(right, inline))
            }

            ConditionExpression::Not(inner) => format!("NOT ({})", self.condition(inner, inline)),

            ConditionExpression::Compare(left, op, right) => format!(
                "{} {} {}",
                self.expression(left, inline),
                match op {
                    ComparisonOp::Eq => "=",
                    ComparisonOp::Ne => "!=",
                    ComparisonOp::Gt => ">",
                    ComparisonOp::Gte => ">=",
                    ComparisonOp::Lt => "<",
                    ComparisonOp::Lte => "<=",
                },
                self.expression(right, inline),
            ),

            ConditionExpression::InSubquery(col, query) => {
                let sql = self
                    .select(query, inline)
                    .unwrap_or_default();
                format!("{} IN ({sql})", col.name)
            }

            ConditionExpression::NotInSubquery(col, query) => {
                let sql = self
                    .select(query, inline)
                    .unwrap_or_default();
                format!("{} NOT IN ({sql})", col.name)
            }

            ConditionExpression::Exists(query) => {
                let sql = self
                    .select(query, inline)
                    .unwrap_or_default();
                format!("EXISTS ({sql})")
            }

            ConditionExpression::NotExists(query) => {
                let sql = self
                    .select(query, inline)
                    .unwrap_or_default();
                format!("NOT EXISTS ({sql})")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use pillar_core::{
        ast::{
            AggregateFn, AggregateFunction, AlterTableStatement, ColumnDefinition, ColumnType,
            CreateMaterializedViewStatement, CreateTableStatement, CreateViewStatement,
            DeleteStatement, DropTableStatement, DropViewStatement, Expression, InsertStatement,
            Interval, Projection, SelectStatement, Statement, TtlClause, UpdateStatement,
        },
        condition::ConditionExpression,
        value::Value,
    };

    use super::Transpiler;

    fn transpile(statement: Statement) -> (String, Vec<Value>) {
        let mut t = Transpiler::new();
        let sql = t.transpile(&statement).unwrap();
        let prepared = t.finish(sql);
        (prepared.sql, prepared.params)
    }

    fn col(name: &str, data_type: ColumnType) -> ColumnDefinition {
        ColumnDefinition::new(name, data_type)
    }

    fn col_nullable(name: &str, data_type: ColumnType) -> ColumnDefinition {
        ColumnDefinition::new(name, data_type).nullable()
    }

    #[test]
    fn test_select_all() {
        let (sql, params) = transpile(Statement::select(SelectStatement::new("events")));
        assert_eq!(sql, "SELECT * FROM events");
        assert!(params.is_empty());
    }

    #[test]
    fn test_select_with_filter() {
        let (sql, params) = transpile(Statement::select(
            SelectStatement::new("events").where_clause(ConditionExpression::eq("id", 42i64)),
        ));
        assert_eq!(sql, "SELECT * FROM events WHERE id = ?");
        assert_eq!(params, vec![Value::Int64(42)]);
    }

    #[test]
    fn test_select_limit_offset() {
        let (sql, params) = transpile(Statement::select(
            SelectStatement::new("events")
                .limit(10u64)
                .offset(20u64),
        ));
        assert_eq!(sql, "SELECT * FROM events LIMIT 10 OFFSET 20");
        assert!(params.is_empty());
    }

    #[test]
    fn test_select_approx_count_distinct() {
        let (sql, params) =
            transpile(Statement::select(SelectStatement::new("events").projections([
                Projection::aggregate(AggregateFunction::approx_count_distinct("user_id")),
            ])));
        assert_eq!(sql, "SELECT uniqHLL12(user_id) FROM events");
        assert!(params.is_empty());
    }

    #[test]
    fn test_select_aggregate_state_and_merge() {
        let (sql, params) =
            transpile(Statement::select(SelectStatement::new("events").projections([
                Projection::aggregate(AggregateFunction::state(AggregateFunction::count_all())),
                Projection::aggregate(AggregateFunction::state(AggregateFunction::avg(
                    "duration_ms",
                ))),
                Projection::aggregate(AggregateFunction::state(AggregateFunction::quantile(
                    0.95,
                    "duration_ms",
                ))),
            ])));
        assert_eq!(
            sql,
            "SELECT countState(*), avgState(duration_ms), quantileState(0.95)(duration_ms) FROM events"
        );
        assert!(params.is_empty());
    }

    #[test]
    fn test_select_aggregate_merge() {
        let (sql, params) =
            transpile(Statement::select(SelectStatement::new("events_by_minute").projections([
                Projection::aggregate(AggregateFunction::merge(AggregateFunction::count_all())),
                Projection::aggregate(AggregateFunction::merge(AggregateFunction::quantile(
                    0.95,
                    "duration_ms",
                ))),
            ])));
        assert_eq!(
            sql,
            "SELECT countMerge(*), quantileMerge(0.95)(duration_ms) FROM events_by_minute"
        );
        assert!(params.is_empty());
    }

    #[test]
    fn test_select_quantile() {
        let (sql, params) =
            transpile(Statement::select(SelectStatement::new("events").projections([
                Projection::aggregate(AggregateFunction::quantile(0.99, "latency")),
            ])));
        assert_eq!(sql, "SELECT quantile(0.99)(latency) FROM events");
        assert!(params.is_empty());
    }

    #[test]
    fn test_insert_single_row() {
        let (sql, params) = transpile(Statement::insert(
            InsertStatement::new("events")
                .columns(["id", "name"])
                .values([[Value::Int64(1), Value::String("foo".into())]]),
        ));
        assert_eq!(sql, "INSERT INTO events (id, name) VALUES (?, ?)");
        assert_eq!(params, vec![Value::Int64(1), Value::String("foo".into())]);
    }

    #[test]
    fn test_insert_multiple_rows() {
        let (sql, params) = transpile(Statement::insert(
            InsertStatement::new("events")
                .columns(["id", "name"])
                .values([
                    vec![Value::Int64(1), Value::String("a".into())],
                    vec![Value::Int64(2), Value::String("b".into())],
                ]),
        ));
        assert_eq!(sql, "INSERT INTO events (id, name) VALUES (?, ?), (?, ?)");
        assert_eq!(
            params,
            vec![
                Value::Int64(1),
                Value::String("a".into()),
                Value::Int64(2),
                Value::String("b".into()),
            ]
        );
    }

    #[test]
    fn test_update_emits_alter_table() {
        let (sql, params) = transpile(Statement::update(
            UpdateStatement::new("events")
                .set([("count", Value::Int32(99))])
                .where_clause(ConditionExpression::eq("id", 1i64)),
        ));
        assert_eq!(sql, "ALTER TABLE events UPDATE count = ? WHERE id = ?");
        assert_eq!(params, vec![Value::Int32(99), Value::Int64(1)]);
    }

    #[test]
    fn test_delete_emits_alter_table() {
        let (sql, params) = transpile(Statement::delete(
            DeleteStatement::new("events").where_clause(ConditionExpression::eq("id", 1i64)),
        ));
        assert_eq!(sql, "ALTER TABLE events DELETE WHERE id = ?");
        assert_eq!(params, vec![Value::Int64(1)]);
    }

    #[test]
    fn test_delete_all() {
        let (sql, params) = transpile(Statement::delete(DeleteStatement::new("events")));
        assert_eq!(sql, "ALTER TABLE events DELETE WHERE 1");
        assert!(params.is_empty());
    }

    #[test]
    fn test_create_table_with_engine_options() {
        let (sql, params) = transpile(Statement::create_table(
            CreateTableStatement::new("events")
                .columns([col("id", ColumnType::UInt64)])
                .option("engine", "MergeTree()")
                .option("order_by", "id"),
        ));
        assert_eq!(sql, "CREATE TABLE events (id UInt64) ENGINE = MergeTree() ORDER BY id");
        assert!(params.is_empty());
    }

    #[test]
    fn test_create_table_low_cardinality_and_datetime64() {
        let (sql, params) =
            transpile(Statement::create_table(CreateTableStatement::new("events").columns([
                col("event_time", ColumnType::datetime64(3)),
                col("event_type", ColumnType::LowCardinalityString),
            ])));
        assert_eq!(
            sql,
            "CREATE TABLE events (event_time DateTime64(3), event_type LowCardinality(String))"
        );
        assert!(params.is_empty());
    }

    #[test]
    fn test_create_table_aggregate_state_column() {
        let (sql, params) = transpile(Statement::create_table(
            CreateTableStatement::new("events_by_minute").columns([
                col(
                    "count",
                    ColumnType::aggregate_state(AggregateFn::count(), [ColumnType::UInt64]),
                ),
                col(
                    "duration_ms_avg",
                    ColumnType::aggregate_state(AggregateFn::avg(), [ColumnType::UInt32]),
                ),
                col(
                    "duration_ms_p95",
                    ColumnType::aggregate_state(AggregateFn::quantile(0.95), [ColumnType::UInt32]),
                ),
            ]),
        ));
        assert_eq!(
            sql,
            "CREATE TABLE events_by_minute (count AggregateFunction(count, UInt64), duration_ms_avg AggregateFunction(avg, UInt32), duration_ms_p95 AggregateFunction(quantile(0.95), UInt32))",
        );
        assert!(params.is_empty());
    }

    #[test]
    fn test_create_table_if_not_exists_nullable() {
        let (sql, params) = transpile(Statement::create_table(
            CreateTableStatement::new("events")
                .if_not_exists()
                .columns([col_nullable("ts", ColumnType::datetime64(3))]),
        ));
        assert_eq!(sql, "CREATE TABLE IF NOT EXISTS events (ts Nullable(DateTime64(3)))");
        assert!(params.is_empty());
    }

    #[test]
    fn test_create_table_with_ttl() {
        let (sql, params) = transpile(Statement::create_table(
            CreateTableStatement::new("events")
                .columns([col("event_time", ColumnType::datetime64(3))])
                .option("engine", "MergeTree()")
                .option("order_by", "event_time")
                .ttl(TtlClause::delete("event_time", Interval::days(90))),
        ));
        assert_eq!(
            sql,
            "CREATE TABLE events (event_time DateTime64(3)) ENGINE = MergeTree() ORDER BY event_time TTL event_time + INTERVAL 90 DAY"
        );
        assert!(params.is_empty());
    }

    #[test]
    fn test_create_table_with_full_storage_definition() {
        let (sql, params) = transpile(Statement::create_table(
            CreateTableStatement::new("events")
                .columns([col("event_time", ColumnType::datetime64(3))])
                .option("engine", "MergeTree")
                .option("order_by", "event_time")
                .option("partition_by", "toYYYYMM(event_time)")
                .option("primary_key", "event_time")
                .option("settings", "index_granularity = 8192")
                .ttl(TtlClause::delete("event_time", Interval::days(90))),
        ));
        assert_eq!(
            sql,
            "CREATE TABLE events (event_time DateTime64(3)) ENGINE = MergeTree ORDER BY event_time PARTITION BY toYYYYMM(event_time) PRIMARY KEY event_time TTL event_time + INTERVAL 90 DAY SETTINGS index_granularity = 8192"
        );
        assert!(params.is_empty());
    }

    #[test]
    fn test_alter_table_add_drop_columns() {
        let (sql, params) = transpile(Statement::alter_table(
            AlterTableStatement::new("events")
                .add_columns([col("severity", ColumnType::UInt8)])
                .drop_columns(["old_col"]),
        ));
        assert_eq!(sql, "ALTER TABLE events ADD COLUMN severity UInt8, DROP COLUMN old_col");
        assert!(params.is_empty());
    }

    #[test]
    fn test_alter_table_modify_ttl() {
        let (sql, params) = transpile(Statement::alter_table(
            AlterTableStatement::new("events")
                .ttl(TtlClause::delete("event_time", Interval::days(30))),
        ));
        assert_eq!(sql, "ALTER TABLE events  MODIFY TTL event_time + INTERVAL 30 DAY");
        assert!(params.is_empty());
    }

    #[test]
    fn test_drop_table_if_exists() {
        let (sql, params) =
            transpile(Statement::drop_table(DropTableStatement::new("events").if_exists()));
        assert_eq!(sql, "DROP TABLE IF EXISTS events");
        assert!(params.is_empty());
    }

    #[test]
    fn test_create_view_inlines_values() {
        let (sql, params) = transpile(Statement::create_view(CreateViewStatement::new(
            "high_severity",
            SelectStatement::new("events").where_clause(ConditionExpression::gte("severity", 3i32)),
        )));
        assert_eq!(sql, "CREATE VIEW high_severity AS SELECT * FROM events WHERE severity >= 3");
        assert!(params.is_empty());
    }

    #[test]
    fn test_create_view_or_replace() {
        let (sql, params) = transpile(Statement::create_view(
            CreateViewStatement::new("high_severity", SelectStatement::new("events")).or_replace(),
        ));
        assert_eq!(sql, "CREATE OR REPLACE VIEW high_severity AS SELECT * FROM events");
        assert!(params.is_empty());
    }

    #[test]
    fn test_create_materialized_view_to_table() {
        let (sql, params) = transpile(Statement::create_materialized_view(
            CreateMaterializedViewStatement::new(
                "high_severity_mv",
                SelectStatement::new("events")
                    .where_clause(ConditionExpression::gte("severity", 3i32)),
            )
            .to_table("high_severity_local")
            .option("engine", "MergeTree()")
            .option("populate", "true"),
        ));
        assert_eq!(
            sql,
            "CREATE MATERIALIZED VIEW high_severity_mv TO high_severity_local POPULATE AS SELECT * FROM events WHERE severity >= 3",
        );
        assert!(params.is_empty());
    }

    #[test]
    fn test_create_materialized_view_with_inner_engine() {
        let (sql, params) = transpile(Statement::create_materialized_view(
            CreateMaterializedViewStatement::new(
                "crawl_log_latency_mv",
                SelectStatement::new("crawl_log"),
            )
            .if_not_exists()
            .option("engine", "AggregatingMergeTree")
            .option("order_by", "(tenant_id, bucket)")
            .option("partition_by", "toYYYYMM(bucket)")
            .option("primary_key", "tenant_id")
            .option("settings", "index_granularity = 1024"),
        ));
        assert_eq!(
            sql,
            "CREATE MATERIALIZED VIEW IF NOT EXISTS crawl_log_latency_mv ENGINE = AggregatingMergeTree ORDER BY (tenant_id, bucket) PARTITION BY toYYYYMM(bucket) PRIMARY KEY tenant_id SETTINGS index_granularity = 1024 AS SELECT * FROM crawl_log",
        );
        assert!(params.is_empty());
    }

    #[test]
    fn test_create_materialized_view_with_inner_engine_populate() {
        let (sql, params) = transpile(Statement::create_materialized_view(
            CreateMaterializedViewStatement::new(
                "crawl_log_latency_mv",
                SelectStatement::new("crawl_log"),
            )
            .option("engine", "AggregatingMergeTree")
            .option("order_by", "bucket")
            .option("populate", "true"),
        ));
        assert_eq!(
            sql,
            "CREATE MATERIALIZED VIEW crawl_log_latency_mv ENGINE = AggregatingMergeTree ORDER BY bucket POPULATE AS SELECT * FROM crawl_log",
        );
        assert!(params.is_empty());
    }

    #[test]
    fn test_create_materialized_view_to_table_omits_storage_definition() {
        let (sql, params) = transpile(Statement::create_materialized_view(
            CreateMaterializedViewStatement::new(
                "crawl_log_latency_mv",
                SelectStatement::new("crawl_log"),
            )
            .to_table("crawl_log_latency")
            .option("engine", "AggregatingMergeTree")
            .option("order_by", "bucket")
            .option("partition_by", "toYYYYMM(bucket)")
            .option("primary_key", "bucket")
            .option("settings", "index_granularity = 1024"),
        ));
        assert_eq!(
            sql,
            "CREATE MATERIALIZED VIEW crawl_log_latency_mv TO crawl_log_latency AS SELECT * FROM crawl_log",
        );
        assert!(params.is_empty());
    }

    #[test]
    fn test_create_materialized_view_or_replace() {
        let (sql, params) = transpile(Statement::create_materialized_view(
            CreateMaterializedViewStatement::new(
                "high_severity_mv",
                SelectStatement::new("events"),
            )
            .or_replace()
            .to_table("high_severity_local"),
        ));
        assert_eq!(
            sql,
            "CREATE OR REPLACE MATERIALIZED VIEW high_severity_mv TO high_severity_local AS SELECT * FROM events",
        );
        assert!(params.is_empty());
    }

    #[test]
    fn test_drop_view() {
        let (sql, params) =
            transpile(Statement::drop_view(DropViewStatement::new("high_severity").if_exists()));
        assert_eq!(sql, "DROP VIEW IF EXISTS high_severity");
        assert!(params.is_empty());
    }

    #[test]
    fn test_drop_materialized_view_emits_drop_table() {
        let (sql, params) = transpile(Statement::drop_view(
            DropViewStatement::new("high_severity_mv").materialized(),
        ));
        assert_eq!(sql, "DROP TABLE high_severity_mv");
        assert!(params.is_empty());
    }

    #[test]
    fn test_condition_and() {
        let (sql, params) =
            transpile(Statement::select(SelectStatement::new("events").where_clause(
                ConditionExpression::eq("id", 1i64).and(ConditionExpression::eq("count", 6i32)),
            )));
        assert_eq!(sql, "SELECT * FROM events WHERE (id = ? AND count = ?)");
        assert_eq!(params, vec![Value::Int64(1), Value::Int32(6)]);
    }

    #[test]
    fn test_insert_empty_returns_error() {
        let mut t = Transpiler::new();
        let result = t.transpile(&Statement::insert(
            InsertStatement::new("events")
                .columns(["id"])
                .values(Vec::<Vec<Value>>::new()),
        ));
        assert!(result.is_err());
    }

    #[test]
    fn test_raw_passthrough() {
        let (sql, params) = transpile(Statement::raw("SELECT 1", [Value::Int32(1)]));
        assert_eq!(sql, "SELECT 1");
        assert_eq!(params, vec![Value::Int32(1)]);
    }

    #[test]
    fn test_interval_expression() {
        let (sql, _) = transpile(Statement::select(
            SelectStatement::new("events")
                .projections([Projection::expr(Expression::interval(Interval::minutes(5)))]),
        ));
        assert_eq!(sql, "SELECT INTERVAL 5 MINUTE FROM events");
    }

    #[test]
    fn test_time_bucket() {
        let (sql, _) = transpile(Statement::select(
            SelectStatement::new("crawl_log_metrics")
                .projections([Projection::expr(Expression::time_bucket(
                    Interval::minutes(5),
                    "bucket",
                ))
                .alias("bucket")])
                .group_by(["bucket"]),
        ));
        assert_eq!(
            sql,
            "SELECT toDateTime64(toStartOfInterval(bucket, INTERVAL 5 MINUTE), 0) AS bucket FROM crawl_log_metrics GROUP BY bucket"
        );
    }
}
