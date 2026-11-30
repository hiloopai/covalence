use covalence_lib_data::Bytes;
use covalence_lib_sqlite::{
    Connection, FromColumn, Params, Result, ResultCode, StepResult, ToSql, Value, ValueRef,
};

#[test]
fn typed_columns_preserve_storage_classes_and_invalid_text() -> Result<()> {
    let connection = Connection::open_in_memory()?;
    let mut statement = connection
        .prepare("SELECT 42, 3.5, 0, -2, NULL, 'hello', x'00FF', CAST(x'FF' AS TEXT), x''")?;
    let mut row = statement.step()?.unwrap();

    assert_eq!(row.column::<i64>(0)?, 42);
    assert_eq!(row.column::<f64>(1)?, 3.5);
    assert!(!row.column::<bool>(2)?);
    assert!(row.column::<bool>(3)?);
    assert_eq!(row.column::<Option<i64>>(0)?, Some(42));
    assert_eq!(row.column::<Option<String>>(4)?, None);
    assert_eq!(row.column::<String>(5)?, "hello");
    assert_eq!(row.column::<Vec<u8>>(6)?, [0, 255]);
    assert_eq!(row.column::<Bytes>(6)?.as_ref(), &[0, 255]);
    assert_eq!(row.column::<[u8; 2]>(6)?, [0, 255]);
    assert_eq!(row.column::<[u8; 0]>(8)?, []);

    assert_eq!(
        [
            row.column::<Value>(4)?,
            row.column::<Value>(0)?,
            row.column::<Value>(1)?,
            row.column::<Value>(5)?,
            row.column::<Value>(6)?,
            row.column::<Value>(7)?,
            row.column::<Value>(8)?,
        ],
        [
            Value::Null,
            Value::Integer(42),
            Value::Real(3.5),
            Value::Text(b"hello".to_vec()),
            Value::Blob(vec![0, 255]),
            Value::Text(vec![255]),
            Value::Blob(Vec::new()),
        ]
    );
    assert_eq!(
        row.column::<f64>(0).unwrap_err().code(),
        ResultCode::MISMATCH
    );
    assert_eq!(
        row.column::<i64>(1).unwrap_err().code(),
        ResultCode::MISMATCH
    );
    assert_eq!(
        row.column::<Option<String>>(0).unwrap_err().code(),
        ResultCode::MISMATCH
    );
    assert_eq!(
        row.column::<Vec<u8>>(5).unwrap_err().code(),
        ResultCode::MISMATCH
    );
    assert_eq!(
        row.column::<String>(6).unwrap_err().code(),
        ResultCode::MISMATCH
    );
    assert_eq!(
        row.column::<String>(7).unwrap_err().code(),
        ResultCode::MISMATCH
    );
    assert_eq!(
        row.column::<[u8; 3]>(6).unwrap_err().code(),
        ResultCode::MISMATCH
    );
    assert_eq!(
        row.column::<Value>(9).unwrap_err().code(),
        ResultCode::MISUSE
    );
    Ok(())
}

#[test]
fn nested_options_do_not_invent_additional_sql_null_states() -> Result<()> {
    let connection = Connection::open_in_memory()?;
    for (input, expected) in [
        (None, None),
        (Some(None), None),
        (Some(Some("hello")), Some(Some(String::from("hello")))),
    ] {
        assert_eq!(
            connection.query_row_with("SELECT ?1", (input,), |row| {
                row.column::<Option<Option<String>>>(0)
            })?,
            Some(expected)
        );
    }
    assert_eq!(
        connection.query_row_with("SELECT NULL WHERE 0", (), |row| {
            row.column::<Option<String>>(0)
        })?,
        None
    );
    assert_eq!(
        connection.query_row_with("SELECT NULL", (), |row| row.column::<Option<String>>(0))?,
        Some(None)
    );
    Ok(())
}

#[test]
fn selected_column_copies_survive_reset_and_connection_drop() -> Result<()> {
    let connection = Connection::open_in_memory()?;
    let mut statement =
        connection.prepare("SELECT ?1, ?2, ?3, CAST(x'FF' AS TEXT), zeroblob(4096)")?;
    let text = String::from("owned text");
    let bytes = Bytes::from_static(b"\0\xffpayload");
    statement.bind((&text, &bytes, b"a\0z"))?;
    drop((text, bytes));
    drop(connection);

    let (text, bytes, fixed, invalid_text) = {
        let mut row = statement.step()?.unwrap();
        (
            row.column::<String>(0)?,
            row.column::<Bytes>(1)?,
            row.column::<[u8; 3]>(2)?,
            row.column::<Value>(3)?,
        )
    };
    statement.reset()?;
    statement.bind(("replacement", b"new", b"abc"))?;
    assert_eq!(
        statement.step()?.unwrap().column::<String>(0)?,
        "replacement"
    );
    statement.finalize()?;

    assert_eq!(text, "owned text");
    assert_eq!(bytes.as_ref(), b"\0\xffpayload");
    assert_eq!(&fixed, b"a\0z");
    assert_eq!(invalid_text, Value::Text(vec![255]));
    Ok(())
}

#[test]
fn tuples_and_legacy_parameter_lists_bind_without_coercion() -> Result<()> {
    let connection = Connection::open_in_memory()?;
    for value in [
        connection.query_row_with("SELECT 1", (), |row| row.column::<i64>(0))?,
        connection.query_row_with("SELECT 1", &[], |row| row.column::<i64>(0))?,
        connection.query_row_with("SELECT 1", &[] as &[ValueRef<'_>], |row| {
            row.column::<i64>(0)
        })?,
    ] {
        assert_eq!(value, Some(1));
    }

    assert_eq!(
        connection.query_row_with("SELECT ?1", (Some(7_i64),), |row| {
            row.column::<Option<i64>>(0)
        })?,
        Some(Some(7))
    );
    assert_eq!(
        connection.query_row_with("SELECT ?1, ?2", (None::<&str>, b"\0\xff"), |row| {
            Ok((row.column::<Option<String>>(0)?, row.column::<[u8; 2]>(1)?))
        })?,
        Some((None, [0, 255]))
    );
    assert_eq!(
        connection.query_row_with(
            "SELECT ?1, ?2, ?3",
            (true, 3.5_f64, String::from("hello")),
            |row| {
                Ok((
                    row.column::<bool>(0)?,
                    row.column::<f64>(1)?,
                    row.column::<String>(2)?,
                ))
            },
        )?,
        Some((true, 3.5, String::from("hello")))
    );
    assert_eq!(
        connection.query_row_with(
            "SELECT ?1, ?2, ?3, ?4",
            (7_i64, b"", vec![1_u8, 2], Bytes::from_static(b"bytes")),
            |row| {
                Ok((
                    row.column::<i64>(0)?,
                    row.column::<[u8; 0]>(1)?,
                    row.column::<Vec<u8>>(2)?,
                    row.column::<Bytes>(3)?,
                ))
            },
        )?,
        Some((7, [], vec![1, 2], Bytes::from_static(b"bytes")))
    );

    let legacy = [ValueRef::Integer(11), ValueRef::Blob(b"legacy")];
    let read = |row: &mut StepResult<'_>| -> Result<(i64, Vec<u8>)> {
        Ok((row.column::<i64>(0)?, row.column::<Vec<u8>>(1)?))
    };
    assert_eq!(
        connection.query_row_with("SELECT ?1, ?2", &legacy, read)?,
        Some((11, b"legacy".to_vec()))
    );
    assert_eq!(
        connection.query_row_with("SELECT ?1, ?2", legacy.as_slice(), read)?,
        Some((11, b"legacy".to_vec()))
    );
    Ok(())
}

#[test]
fn parameter_counts_match_the_highest_sqlite_index() -> Result<()> {
    let connection = Connection::open_in_memory()?;
    let mut statement = connection.prepare("SELECT ?2")?;
    assert_eq!(statement.bind(()).unwrap_err().code(), ResultCode::MISUSE);
    assert_eq!(statement.bind(&[]).unwrap_err().code(), ResultCode::MISUSE);
    assert_eq!(
        statement.bind(&[ValueRef::Integer(1)]).unwrap_err().code(),
        ResultCode::MISUSE
    );
    assert_eq!(
        statement.bind((1_i64, 2_i64, 3_i64)).unwrap_err().code(),
        ResultCode::MISUSE
    );
    assert_eq!(
        statement.query_row_with((9_i64, 11_i64), |row| row.column::<i64>(0))?,
        Some(11)
    );
    assert_eq!(
        connection
            .prepare("SELECT 1")?
            .bind((1_i64,))
            .unwrap_err()
            .code(),
        ResultCode::MISUSE
    );
    Ok(())
}

#[test]
fn user_types_extend_column_and_parameter_conversions() -> Result<()> {
    #[derive(Debug, PartialEq)]
    struct Revision(i64);

    impl FromColumn for Revision {
        fn from_column(row: &mut StepResult<'_>, index: usize) -> Result<Self> {
            row.column::<i64>(index).map(Self)
        }
    }

    impl ToSql for Revision {
        fn to_sql(&self) -> ValueRef<'_> {
            self.0.to_sql()
        }
    }

    struct RevisionParams<'a> {
        revision: &'a Revision,
        name: &'a str,
    }

    impl Params for RevisionParams<'_> {
        fn values(&self) -> impl ExactSizeIterator<Item = ValueRef<'_>> {
            [self.revision.to_sql(), self.name.to_sql()].into_iter()
        }
    }

    let connection = Connection::open_in_memory()?;
    connection.execute("CREATE TABLE revision (number INTEGER, name TEXT)", ())?;
    let revision = Revision(23);
    connection.execute(
        "INSERT INTO revision VALUES (?1, ?2)",
        RevisionParams {
            revision: &revision,
            name: "first",
        },
    )?;
    let copied = connection
        .query_row_with("SELECT number, name FROM revision", (), |row| {
            Ok((row.column::<Revision>(0)?, row.column::<String>(1)?))
        })?
        .unwrap();
    assert_eq!(
        connection
            .query_row_with("SELECT '23'", (), |row| row.column::<Revision>(0))
            .unwrap_err()
            .code(),
        ResultCode::MISMATCH
    );
    drop(connection);
    assert_eq!(copied, (revision, String::from("first")));
    Ok(())
}
