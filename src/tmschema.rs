//! Typed rows of the `TMSCHEMA` rowsets, which describe a model's tables, columns, measures and so on.
//!
//! [`Connection::metadata`](crate::Connection::metadata) reads them. They hold what the engine sends,
//! uninterpreted: a kind or state is a number, and an object refers to another by `u64` ID. A reference to
//! nothing is `None` in some columns and 0 in others. Microsoft documents the columns and numbers in
//! [\[MS-SSAS-T\]](https://learn.microsoft.com/openspecs/sql_server_protocols/ms-ssas-t).
//!
//! A field is an `Option` if the engine can leave it out, for example because the model is older than
//! that property. For a rowset or column that is not here, use
//! [`Connection::discover`](crate::Connection::discover). Left out on purpose are the members of
//! roles, which are people, and data sources, which hold connection details.
//!
//! The function and calendar readers have not been tested with populated rowsets.
//! Function columns follow the specification; calendar columns are inferred from
//! the restrictions reported by the engine.

use crate::{Error, Result, Rowset, Value};
use chrono::NaiveDateTime;

/// A row of a `TMSCHEMA` rowset. Only the types in this module implement it.
pub trait MetadataRow: Sized + sealed::Sealed {
    /// The rowset's name.
    const ROWSET: &'static str;

    /// The columns that are read, in field order.
    const COLUMNS: &'static [&'static str];

    /// Converts a rowset, for example one that you restricted with a
    /// [`DiscoverRequest`](crate::DiscoverRequest).
    fn from_rowset(rowset: Rowset) -> Result<Vec<Self>>;
}

mod sealed {
    pub trait Sealed {}
}

macro_rules! rowsets {
    ($($(#[$doc:meta])* $name:ident = $rowset:literal {
        $($field:ident: $type:ty = $column:literal,)*
    })*) => {$(
        $(#[$doc])*
        #[doc = concat!("\n\nA row of `", $rowset, "`.")]
        #[derive(Clone, Debug, PartialEq)]
        #[non_exhaustive]
        pub struct $name {
            $(
                #[doc = concat!("`", $column, "`")]
                pub $field: $type,
            )*
        }

        impl sealed::Sealed for $name {}

        impl MetadataRow for $name {
            const ROWSET: &'static str = $rowset;
            const COLUMNS: &'static [&'static str] = &[$($column),*];

            fn from_rowset(rowset: Rowset) -> Result<Vec<Self>> {
                let mut places = Self::COLUMNS.iter().map(|c| rowset.column_index(c));
                $(let $field = places.next().flatten();)*
                let read = |mut row: Vec<Value>| {
                    Ok(Self {
                        $($field: take(&mut row, $field, $rowset, $column)?,)*
                    })
                };
                rowset.rows.into_iter().map(read).collect()
            }
        }
    )*};
}

fn take<T: Cell>(row: &mut [Value], place: Option<usize>, rowset: &str, column: &str) -> Result<T> {
    let value = place.and_then(|i| row.get_mut(i));
    let value = value.map_or(Value::Blank, |v| std::mem::replace(v, Value::Blank));
    // The value itself stays out of the error, because it can come from the model.
    T::from_value(value)
        .ok_or_else(|| Error::Protocol(format!("{rowset} has an unusable value in {column}")))
}

trait Cell: Sized {
    fn from_value(value: Value) -> Option<Self>;
}

macro_rules! cells {
    ($($variant:ident($type:ty))*) => {$(
        impl Cell for $type {
            fn from_value(value: Value) -> Option<Self> {
                match value {
                    Value::$variant(v) => Some(v),
                    _ => None,
                }
            }
        }
    )*};
}

cells! { Integer(i64) Text(String) Boolean(bool) DateTime(NaiveDateTime) }

impl Cell for u64 {
    fn from_value(value: Value) -> Option<Self> {
        match value {
            Value::Integer(n) => n.try_into().ok(),
            // Discover represents unsignedLong above i64::MAX as a decimal.
            Value::Decimal(n) if n.is_integer() => n.try_into().ok(),
            _ => None,
        }
    }
}

impl<T: Cell> Cell for Option<T> {
    fn from_value(value: Value) -> Option<Self> {
        match value {
            Value::Blank => Some(None),
            value => T::from_value(value).map(Some),
        }
    }
}

rowsets! {
    /// The model itself. There is always one row.
    Model = "TMSCHEMA_MODEL" {
        id: u64 = "ID",
        name: Option<String> = "Name",
        description: Option<String> = "Description",
        storage_location: Option<String> = "StorageLocation",
        default_mode: Option<i64> = "DefaultMode",
        default_data_view: Option<i64> = "DefaultDataView",
        culture: Option<String> = "Culture",
        collation: Option<String> = "Collation",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        structure_modified_time: Option<NaiveDateTime> = "StructureModifiedTime",
        version: Option<i64> = "Version",
        data_access_options: Option<String> = "DataAccessOptions",
        default_measure_id: Option<u64> = "DefaultMeasureID",
        default_power_bi_data_source_version: Option<i64> = "DefaultPowerBIDataSourceVersion",
        force_unique_names: Option<bool> = "ForceUniqueNames",
        discourage_implicit_measures: Option<bool> = "DiscourageImplicitMeasures",
        data_source_variables_override_behavior: Option<i64> = "DataSourceVariablesOverrideBehavior",
        data_source_default_max_connections: Option<i64> = "DataSourceDefaultMaxConnections",
        source_query_culture: Option<String> = "SourceQueryCulture",
        m_attributes: Option<String> = "MAttributes",
        discourage_composite_models: Option<bool> = "DiscourageCompositeModels",
        automatic_aggregation_options: Option<String> = "AutomaticAggregationOptions",
        disable_auto_exists: Option<i64> = "DisableAutoExists",
        max_parallelism_per_refresh: Option<i64> = "MaxParallelismPerRefresh",
        max_parallelism_per_query: Option<i64> = "MaxParallelismPerQuery",
        direct_lake_behavior: Option<i64> = "DirectLakeBehavior",
        value_filter_behavior: Option<i64> = "ValueFilterBehavior",
        version_marker: Option<String> = "VersionMarker",
    }

    /// A table.
    Table = "TMSCHEMA_TABLES" {
        id: u64 = "ID",
        model_id: Option<u64> = "ModelID",
        name: String = "Name",
        data_category: Option<String> = "DataCategory",
        description: Option<String> = "Description",
        is_hidden: Option<bool> = "IsHidden",
        table_storage_id: Option<u64> = "TableStorageID",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        structure_modified_time: Option<NaiveDateTime> = "StructureModifiedTime",
        system_flags: Option<i64> = "SystemFlags",
        show_as_variations_only: Option<bool> = "ShowAsVariationsOnly",
        is_private: Option<bool> = "IsPrivate",
        default_detail_rows_definition_id: Option<u64> = "DefaultDetailRowsDefinitionID",
        alternate_source_precedence: Option<i64> = "AlternateSourcePrecedence",
        refresh_policy_id: Option<u64> = "RefreshPolicyID",
        calculation_group_id: Option<u64> = "CalculationGroupID",
        exclude_from_model_refresh: Option<bool> = "ExcludeFromModelRefresh",
        lineage_tag: Option<String> = "LineageTag",
        source_lineage_tag: Option<String> = "SourceLineageTag",
        system_managed: Option<bool> = "SystemManaged",
        exclude_from_automatic_aggregations: Option<bool> = "ExcludeFromAutomaticAggregations",
    }

    /// A column. A calculated table's columns have an `inferred_name` and may lack an
    /// `explicit_name`.
    Column = "TMSCHEMA_COLUMNS" {
        id: u64 = "ID",
        table_id: u64 = "TableID",
        explicit_name: Option<String> = "ExplicitName",
        inferred_name: Option<String> = "InferredName",
        explicit_data_type: Option<i64> = "ExplicitDataType",
        inferred_data_type: Option<i64> = "InferredDataType",
        data_category: Option<String> = "DataCategory",
        description: Option<String> = "Description",
        is_hidden: Option<bool> = "IsHidden",
        state: Option<i64> = "State",
        is_unique: Option<bool> = "IsUnique",
        is_key: Option<bool> = "IsKey",
        is_nullable: Option<bool> = "IsNullable",
        alignment: Option<i64> = "Alignment",
        table_detail_position: Option<i64> = "TableDetailPosition",
        is_default_label: Option<bool> = "IsDefaultLabel",
        is_default_image: Option<bool> = "IsDefaultImage",
        summarize_by: Option<i64> = "SummarizeBy",
        column_storage_id: Option<u64> = "ColumnStorageID",
        type_: Option<i64> = "Type",
        source_column: Option<String> = "SourceColumn",
        column_origin_id: Option<u64> = "ColumnOriginID",
        expression: Option<String> = "Expression",
        format_string: Option<String> = "FormatString",
        is_available_in_mdx: Option<bool> = "IsAvailableInMDX",
        sort_by_column_id: Option<u64> = "SortByColumnID",
        attribute_hierarchy_id: Option<u64> = "AttributeHierarchyID",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        structure_modified_time: Option<NaiveDateTime> = "StructureModifiedTime",
        refreshed_time: Option<NaiveDateTime> = "RefreshedTime",
        system_flags: Option<i64> = "SystemFlags",
        keep_unique_rows: Option<bool> = "KeepUniqueRows",
        display_ordinal: Option<i64> = "DisplayOrdinal",
        error_message: Option<String> = "ErrorMessage",
        source_provider_type: Option<String> = "SourceProviderType",
        display_folder: Option<String> = "DisplayFolder",
        encoding_hint: Option<i64> = "EncodingHint",
        related_column_details_id: Option<u64> = "RelatedColumnDetailsID",
        alternate_of_id: Option<u64> = "AlternateOfID",
        lineage_tag: Option<String> = "LineageTag",
        source_lineage_tag: Option<String> = "SourceLineageTag",
    }

    /// A measure.
    Measure = "TMSCHEMA_MEASURES" {
        id: u64 = "ID",
        table_id: u64 = "TableID",
        name: String = "Name",
        description: Option<String> = "Description",
        data_type: Option<i64> = "DataType",
        expression: Option<String> = "Expression",
        format_string: Option<String> = "FormatString",
        is_hidden: Option<bool> = "IsHidden",
        state: Option<i64> = "State",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        structure_modified_time: Option<NaiveDateTime> = "StructureModifiedTime",
        kpi_id: Option<u64> = "KPIID",
        is_simple_measure: Option<bool> = "IsSimpleMeasure",
        error_message: Option<String> = "ErrorMessage",
        display_folder: Option<String> = "DisplayFolder",
        detail_rows_definition_id: Option<u64> = "DetailRowsDefinitionID",
        data_category: Option<String> = "DataCategory",
        format_string_definition_id: Option<u64> = "FormatStringDefinitionID",
        lineage_tag: Option<String> = "LineageTag",
        source_lineage_tag: Option<String> = "SourceLineageTag",
    }

    /// A relationship between two columns.
    Relationship = "TMSCHEMA_RELATIONSHIPS" {
        id: u64 = "ID",
        model_id: Option<u64> = "ModelID",
        name: Option<String> = "Name",
        is_active: Option<bool> = "IsActive",
        type_: Option<i64> = "Type",
        cross_filtering_behavior: Option<i64> = "CrossFilteringBehavior",
        join_on_date_behavior: Option<i64> = "JoinOnDateBehavior",
        rely_on_referential_integrity: Option<bool> = "RelyOnReferentialIntegrity",
        from_table_id: u64 = "FromTableID",
        from_column_id: u64 = "FromColumnID",
        from_cardinality: Option<i64> = "FromCardinality",
        to_table_id: u64 = "ToTableID",
        to_column_id: u64 = "ToColumnID",
        to_cardinality: Option<i64> = "ToCardinality",
        state: Option<i64> = "State",
        relationship_storage_id: Option<u64> = "RelationshipStorageID",
        relationship_storage2_id: Option<u64> = "RelationshipStorage2ID",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        refreshed_time: Option<NaiveDateTime> = "RefreshedTime",
        security_filtering_behavior: Option<i64> = "SecurityFilteringBehavior",
    }

    /// Where a table's rows come from. For a calculated table this holds its DAX expression.
    Partition = "TMSCHEMA_PARTITIONS" {
        id: u64 = "ID",
        table_id: u64 = "TableID",
        name: Option<String> = "Name",
        description: Option<String> = "Description",
        data_source_id: Option<u64> = "DataSourceID",
        query_definition: Option<String> = "QueryDefinition",
        state: Option<i64> = "State",
        type_: Option<i64> = "Type",
        partition_storage_id: Option<u64> = "PartitionStorageID",
        mode: Option<i64> = "Mode",
        data_view: Option<i64> = "DataView",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        refreshed_time: Option<NaiveDateTime> = "RefreshedTime",
        system_flags: Option<i64> = "SystemFlags",
        error_message: Option<String> = "ErrorMessage",
        retain_data_till_force_calculate: Option<bool> = "RetainDataTillForceCalculate",
        range_start: Option<NaiveDateTime> = "RangeStart",
        range_end: Option<NaiveDateTime> = "RangeEnd",
        range_granularity: Option<i64> = "RangeGranularity",
        refresh_bookmark: Option<String> = "RefreshBookmark",
        query_group_id: Option<u64> = "QueryGroupID",
        expression_source_id: Option<u64> = "ExpressionSourceID",
        m_attributes: Option<String> = "MAttributes",
        data_coverage_definition_id: Option<u64> = "DataCoverageDefinitionID",
        schema_name: Option<String> = "SchemaName",
    }

    /// A hierarchy that a user defined.
    Hierarchy = "TMSCHEMA_HIERARCHIES" {
        id: u64 = "ID",
        table_id: u64 = "TableID",
        name: String = "Name",
        description: Option<String> = "Description",
        is_hidden: Option<bool> = "IsHidden",
        state: Option<i64> = "State",
        hierarchy_storage_id: Option<u64> = "HierarchyStorageID",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        structure_modified_time: Option<NaiveDateTime> = "StructureModifiedTime",
        refreshed_time: Option<NaiveDateTime> = "RefreshedTime",
        display_folder: Option<String> = "DisplayFolder",
        hide_members: Option<i64> = "HideMembers",
        lineage_tag: Option<String> = "LineageTag",
        source_lineage_tag: Option<String> = "SourceLineageTag",
    }

    /// A level of a [`Hierarchy`].
    Level = "TMSCHEMA_LEVELS" {
        id: u64 = "ID",
        hierarchy_id: u64 = "HierarchyID",
        ordinal: Option<i64> = "Ordinal",
        name: String = "Name",
        description: Option<String> = "Description",
        column_id: u64 = "ColumnID",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        lineage_tag: Option<String> = "LineageTag",
        source_lineage_tag: Option<String> = "SourceLineageTag",
    }

    /// What makes a table a calculation group.
    CalculationGroup = "TMSCHEMA_CALCULATION_GROUPS" {
        id: u64 = "ID",
        table_id: u64 = "TableID",
        description: Option<String> = "Description",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        precedence: Option<i64> = "Precedence",
    }

    /// An item of a [`CalculationGroup`].
    CalculationItem = "TMSCHEMA_CALCULATION_ITEMS" {
        id: u64 = "ID",
        calculation_group_id: u64 = "CalculationGroupID",
        format_string_definition_id: Option<u64> = "FormatStringDefinitionID",
        name: String = "Name",
        description: Option<String> = "Description",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        state: Option<i64> = "State",
        error_message: Option<String> = "ErrorMessage",
        expression: Option<String> = "Expression",
        ordinal: Option<i64> = "Ordinal",
    }

    /// What a [`CalculationGroup`] does when no item, or more than one, is selected.
    CalculationExpression = "TMSCHEMA_CALCULATION_EXPRESSIONS" {
        id: u64 = "ID",
        calculation_group_id: u64 = "CalculationGroupID",
        format_string_definition_id: Option<u64> = "FormatStringDefinitionID",
        description: Option<String> = "Description",
        expression: Option<String> = "Expression",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        state: Option<i64> = "State",
        error_message: Option<String> = "ErrorMessage",
        selection_mode: Option<i64> = "SelectionMode",
    }

    /// A format string written in DAX, for a measure or calculation item.
    FormatStringDefinition = "TMSCHEMA_FORMAT_STRING_DEFINITIONS" {
        id: u64 = "ID",
        object_id: u64 = "ObjectID",
        object_type: i64 = "ObjectType",
        expression: Option<String> = "Expression",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        state: Option<i64> = "State",
        error_message: Option<String> = "ErrorMessage",
    }

    /// The DAX behind `DETAILROWS`, for a measure or table.
    DetailRowsDefinition = "TMSCHEMA_DETAIL_ROWS_DEFINITIONS" {
        id: u64 = "ID",
        object_id: u64 = "ObjectID",
        object_type: i64 = "ObjectType",
        expression: Option<String> = "Expression",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        state: Option<i64> = "State",
        error_message: Option<String> = "ErrorMessage",
    }

    /// A DAX function that a user defined. Needs a model at compatibility level 1702 or higher.
    Function = "TMSCHEMA_FUNCTIONS" {
        id: u64 = "ID",
        model_id: Option<u64> = "ModelID",
        name: String = "Name",
        description: Option<String> = "Description",
        expression: Option<String> = "Expression",
        is_hidden: Option<bool> = "IsHidden",
        state: Option<i64> = "State",
        error_message: Option<String> = "ErrorMessage",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        structure_modified_time: Option<NaiveDateTime> = "StructureModifiedTime",
        lineage_tag: Option<String> = "LineageTag",
        source_lineage_tag: Option<String> = "SourceLineageTag",
    }

    /// A calendar for time intelligence. Needs a model at compatibility level 1701 or higher.
    ///
    /// The fields of the calendar types are not yet confirmed against a real calendar.
    Calendar = "TMSCHEMA_CALENDARS" {
        id: u64 = "ID",
        table_id: u64 = "TableID",
        name: String = "Name",
        description: Option<String> = "Description",
        lineage_tag: Option<String> = "LineageTag",
        source_lineage_tag: Option<String> = "SourceLineageTag",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
    }

    /// The columns that give one unit of time in a [`Calendar`].
    CalendarColumnGroup = "TMSCHEMA_CALENDAR_COLUMN_GROUPS" {
        id: u64 = "ID",
        calendar_id: u64 = "CalendarID",
        time_unit: Option<i64> = "TimeUnit",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
    }

    /// A column in a [`CalendarColumnGroup`].
    CalendarColumnReference = "TMSCHEMA_CALENDAR_COLUMN_REFERENCES" {
        id: u64 = "ID",
        calendar_column_group_id: u64 = "CalendarColumnGroupID",
        column_id: u64 = "ColumnID",
        is_primary_column: Option<bool> = "IsPrimaryColumn",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
    }

    /// A security role.
    Role = "TMSCHEMA_ROLES" {
        id: u64 = "ID",
        model_id: Option<u64> = "ModelID",
        name: String = "Name",
        description: Option<String> = "Description",
        model_permission: Option<i64> = "ModelPermission",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
    }

    /// A [`Role`]'s row filter on a table, in DAX.
    TablePermission = "TMSCHEMA_TABLE_PERMISSIONS" {
        id: u64 = "ID",
        role_id: u64 = "RoleID",
        table_id: u64 = "TableID",
        filter_expression: Option<String> = "FilterExpression",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        state: Option<i64> = "State",
        error_message: Option<String> = "ErrorMessage",
        metadata_permission: Option<i64> = "MetadataPermission",
    }

    /// A [`Role`]'s access to a column.
    ColumnPermission = "TMSCHEMA_COLUMN_PERMISSIONS" {
        id: u64 = "ID",
        table_permission_id: u64 = "TablePermissionID",
        column_id: u64 = "ColumnID",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        metadata_permission: Option<i64> = "MetadataPermission",
    }

    /// A shared Power Query expression or parameter.
    NamedExpression = "TMSCHEMA_EXPRESSIONS" {
        id: u64 = "ID",
        model_id: Option<u64> = "ModelID",
        name: String = "Name",
        description: Option<String> = "Description",
        kind: Option<i64> = "Kind",
        expression: Option<String> = "Expression",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
        query_group_id: Option<u64> = "QueryGroupID",
        parameter_values_column_id: Option<u64> = "ParameterValuesColumnID",
        m_attributes: Option<String> = "MAttributes",
        lineage_tag: Option<String> = "LineageTag",
        source_lineage_tag: Option<String> = "SourceLineageTag",
        remote_parameter_name: Option<String> = "RemoteParameterName",
        expression_source_id: Option<u64> = "ExpressionSourceID",
    }

    /// The target, status and trend of a measure.
    Kpi = "TMSCHEMA_KPIS" {
        id: u64 = "ID",
        measure_id: u64 = "MeasureID",
        description: Option<String> = "Description",
        target_description: Option<String> = "TargetDescription",
        target_expression: Option<String> = "TargetExpression",
        target_format_string: Option<String> = "TargetFormatString",
        status_graphic: Option<String> = "StatusGraphic",
        status_description: Option<String> = "StatusDescription",
        status_expression: Option<String> = "StatusExpression",
        trend_graphic: Option<String> = "TrendGraphic",
        trend_description: Option<String> = "TrendDescription",
        trend_expression: Option<String> = "TrendExpression",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
    }

    /// Another way to show a column, such as its automatic date hierarchy.
    Variation = "TMSCHEMA_VARIATIONS" {
        id: u64 = "ID",
        column_id: u64 = "ColumnID",
        name: String = "Name",
        description: Option<String> = "Description",
        relationship_id: Option<u64> = "RelationshipID",
        default_hierarchy_id: Option<u64> = "DefaultHierarchyID",
        default_column_id: Option<u64> = "DefaultColumnID",
        is_default: Option<bool> = "IsDefault",
    }

    /// What a column of an aggregation table summarizes.
    AlternateOf = "TMSCHEMA_ALTERNATE_OF_DEFINITIONS" {
        id: u64 = "ID",
        column_id: u64 = "ColumnID",
        base_column_id: Option<u64> = "BaseColumnID",
        base_table_id: Option<u64> = "BaseTableID",
        summarization: Option<i64> = "Summarization",
    }

    /// The parent of a column's [`GroupByColumn`]s.
    RelatedColumnDetails = "TMSCHEMA_RELATED_COLUMN_DETAILS" {
        id: u64 = "ID",
        column_id: u64 = "ColumnID",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
    }

    /// A column that must be grouped together with another one.
    GroupByColumn = "TMSCHEMA_GROUP_BY_COLUMNS" {
        id: u64 = "ID",
        related_column_details_id: u64 = "RelatedColumnDetailsID",
        grouping_column_id: u64 = "GroupingColumnID",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
    }

    /// A named text that a tool attached to an object.
    Annotation = "TMSCHEMA_ANNOTATIONS" {
        id: u64 = "ID",
        object_id: u64 = "ObjectID",
        object_type: i64 = "ObjectType",
        name: String = "Name",
        value: Option<String> = "Value",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
    }

    /// A named value attached to an object, such as the marker of a field parameter.
    ExtendedProperty = "TMSCHEMA_EXTENDED_PROPERTIES" {
        id: u64 = "ID",
        object_id: u64 = "ObjectID",
        object_type: i64 = "ObjectType",
        name: String = "Name",
        type_: Option<i64> = "Type",
        value: Option<String> = "Value",
        modified_time: Option<NaiveDateTime> = "ModifiedTime",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reply::Reply;

    fn functions(columns: &str, row: &str) -> Result<Vec<Function>> {
        let reply = format!(
            r#"<Envelope><Body><DiscoverResponse><return><root><schema>
            <complexType name="row">{columns}</complexType>
            </schema>{row}</root></return></DiscoverResponse></Body></Envelope>"#
        );
        Function::from_rowset(
            Reply::read(reply.as_bytes(), false)
                .unwrap()
                .rowsets
                .remove(0),
        )
    }

    const ID: &str = r#"<element name="ID" type="unsignedLong"/>"#;
    const NAME: &str = r#"<element name="Name" type="string"/>"#;

    #[test]
    fn ids_and_references_span_the_unsigned_long_range() {
        let columns = format!(r#"{ID}{NAME}<element name="ModelID" type="unsignedLong"/>"#);
        let rows = "<row><ID>0</ID><Name>x</Name><ModelID>7</ModelID></row>\
            <row><ID>9223372036854775808</ID><Name>y</Name><ModelID>18446744073709551615</ModelID></row>\
            <row><ID type=\"decimal\">12.00</ID><Name>z</Name></row>";
        let functions = functions(&columns, rows).unwrap();
        assert_eq!((functions[0].id, functions[0].model_id), (0, Some(7)));
        assert_eq!(functions[1].id, 9_223_372_036_854_775_808);
        assert_eq!(functions[1].model_id, Some(u64::MAX));
        assert_eq!(functions[2].id, 12);
    }

    #[test]
    fn columns_are_found_by_name_and_may_be_missing() {
        let columns = format!(
            r#"{NAME}<element name="New" type="string"/><element name="IsHidden" type="boolean"/>
            <element name="Description" type="string"/>{ID}"#
        );
        let row = "<row><Name>Double</Name><New>?</New><IsHidden>true</IsHidden><ID>7</ID></row>";
        let functions = functions(&columns, row).unwrap();
        assert_eq!(functions.len(), 1);
        let function = &functions[0];
        assert_eq!((function.id, function.name.as_str()), (7, "Double"));
        assert_eq!(function.is_hidden, Some(true));
        assert_eq!(function.description, None);
        assert_eq!(function.expression, None);
    }

    #[test]
    fn an_unusable_row_is_an_error() {
        let text_id = r#"<element name="ID" type="string"/>"#;
        let decimal_id = r#"<element name="ID" type="decimal"/>"#;
        for (columns, row) in [
            (format!("{ID}{NAME}"), "<row><ID>1</ID></row>"),
            (ID.to_owned(), "<row><ID>1</ID></row>"),
            (
                format!(r#"<element name="ID" type="long"/>{NAME}"#),
                "<row><ID>-1</ID><Name>x</Name></row>",
            ),
            (
                format!("{decimal_id}{NAME}"),
                "<row><ID>1.5</ID><Name>x</Name></row>",
            ),
            (
                format!("{decimal_id}{NAME}"),
                "<row><ID>18446744073709551616</ID><Name>x</Name></row>",
            ),
            (
                format!("{text_id}{NAME}"),
                "<row><ID>secret</ID><Name>x</Name></row>",
            ),
        ] {
            let error = functions(&columns, row).unwrap_err();
            assert!(matches!(error, Error::Protocol(_)), "{error}");
            assert!(!error.to_string().contains("secret"));
        }
    }
}
