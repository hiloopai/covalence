use covalence_cas_prolly::Error;
use covalence_lib_python::pyo3::PyErr;

use crate::{errors::Class, fail, raise, raise_as};

pub(super) fn error(e: Error) -> PyErr {
    match e {
        Error::Cas { source } => raise(source),
        Error::Missing { .. } => raise_as(Class::Store, e),
        Error::Unsorted { .. } | Error::TooLarge | Error::Encode { .. } => fail(e),
        _ => raise_as(Class::Integrity, e),
    }
}
