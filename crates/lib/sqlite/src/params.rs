#![forbid(unsafe_code)]

use covalence_lib_data::Bytes;

use crate::ValueRef;

/// A Rust value that can be copied into a SQLite parameter.
///
/// `Option<T>` binds `None` as SQL NULL. Nested options such as `Some(None)`
/// also bind NULL; SQL cannot preserve those distinct Rust states.
pub trait ToSql {
    /// Borrows the value's SQLite representation until it is copied when bound.
    fn to_sql(&self) -> ValueRef<'_>;
}

impl ToSql for ValueRef<'_> {
    fn to_sql(&self) -> ValueRef<'_> {
        *self
    }
}

impl ToSql for i64 {
    fn to_sql(&self) -> ValueRef<'_> {
        ValueRef::Integer(*self)
    }
}

macro_rules! integer_parameters {
    ($($ty:ty),+ $(,)?) => {$(
        impl ToSql for $ty {
            fn to_sql(&self) -> ValueRef<'_> {
                ValueRef::Integer(i64::from(*self))
            }
        }
    )+};
}

integer_parameters!(i32, u8, u16, u32);

impl ToSql for f64 {
    fn to_sql(&self) -> ValueRef<'_> {
        ValueRef::Real(*self)
    }
}

impl ToSql for bool {
    fn to_sql(&self) -> ValueRef<'_> {
        ValueRef::Integer(i64::from(*self))
    }
}

impl ToSql for str {
    fn to_sql(&self) -> ValueRef<'_> {
        ValueRef::Text(self)
    }
}

impl ToSql for String {
    fn to_sql(&self) -> ValueRef<'_> {
        ValueRef::Text(self.as_str())
    }
}

impl ToSql for [u8] {
    fn to_sql(&self) -> ValueRef<'_> {
        ValueRef::Blob(self)
    }
}

impl ToSql for Vec<u8> {
    fn to_sql(&self) -> ValueRef<'_> {
        ValueRef::Blob(self.as_slice())
    }
}

impl<const N: usize> ToSql for [u8; N] {
    fn to_sql(&self) -> ValueRef<'_> {
        ValueRef::Blob(self.as_slice())
    }
}

impl ToSql for Bytes {
    fn to_sql(&self) -> ValueRef<'_> {
        ValueRef::Blob(self.as_ref())
    }
}

impl<T: ToSql> ToSql for Option<T> {
    fn to_sql(&self) -> ValueRef<'_> {
        match self {
            Some(value) => value.to_sql(),
            None => ValueRef::Null,
        }
    }
}

impl<T: ToSql + ?Sized> ToSql for &T {
    fn to_sql(&self) -> ValueRef<'_> {
        (**self).to_sql()
    }
}

/// A positional parameter list for a prepared SQL statement.
///
/// Use `()` for no parameters, a tuple of up to four values, or a borrowed
/// slice or array of [`ValueRef`] values.
///
/// ```
/// use covalence_lib_sqlite::Connection;
///
/// let connection = Connection::open_in_memory()?;
/// connection.execute("CREATE TABLE example (number INTEGER, text TEXT)", ())?;
/// connection.execute("INSERT INTO example VALUES (?1, ?2)", (7_i64, "hello"))?;
/// # Ok::<(), covalence_lib_sqlite::Error>(())
/// ```
pub trait Params {
    /// Returns each parameter in binding order with its exact count.
    fn values(&self) -> impl ExactSizeIterator<Item = ValueRef<'_>>;
}

impl Params for () {
    fn values(&self) -> impl ExactSizeIterator<Item = ValueRef<'_>> {
        std::iter::empty()
    }
}

impl Params for &[ValueRef<'_>] {
    fn values(&self) -> impl ExactSizeIterator<Item = ValueRef<'_>> {
        self.iter().copied()
    }
}

impl<const N: usize> Params for &[ValueRef<'_>; N] {
    fn values(&self) -> impl ExactSizeIterator<Item = ValueRef<'_>> {
        self.iter().copied()
    }
}

macro_rules! tuple_params {
    ($($value:ident: $index:tt),+ $(,)?) => {
        impl<$($value: ToSql),+> Params for ($($value,)+) {
            fn values(&self) -> impl ExactSizeIterator<Item = ValueRef<'_>> {
                [$(self.$index.to_sql()),+].into_iter()
            }
        }
    };
}

tuple_params!(A: 0);
tuple_params!(A: 0, B: 1);
tuple_params!(A: 0, B: 1, C: 2);
tuple_params!(A: 0, B: 1, C: 2, D: 3);
