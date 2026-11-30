"""The public API is documented, under its public names, with examples that run."""

import ast
import doctest
import importlib.resources
import inspect
import types
import unittest
from pathlib import Path

import covalence
import pytest


def public_classes():
    """The classes `covalence.__all__` names."""
    for name in covalence.__all__:
        value = getattr(covalence, name)
        if isinstance(value, type):
            yield name, value


def native_functions():
    """Public functions defined in the extension module."""
    for name in covalence.__all__:
        value = getattr(covalence, name)
        if inspect.isbuiltin(value):
            yield name, value


def public_members(cls):
    """The members `cls` defines: public names, and dunder methods with docs of their own."""
    for name, value in vars(cls).items():
        if not name.startswith("_"):
            yield name, getattr(cls, name)
        elif isinstance(value, (types.FunctionType, types.MethodDescriptorType)):
            yield name, value


def public_docs():
    """Each public class and member by qualified name, with its docstring."""
    for name, cls in public_classes():
        yield name, cls.__doc__
        for member, value in public_members(cls):
            yield f"{name}.{member}", value.__doc__
    for name, value in native_functions():
        yield name, value.__doc__
    for name in covalence.config.__all__:
        yield f"config.{name}", getattr(covalence.config, name).__doc__


class TestDocs(unittest.TestCase):
    def test_public_names_are_covalence(self) -> None:
        self.assertNotIn("_native", covalence.__all__)
        for name, cls in public_classes():
            self.assertEqual((cls.__module__, cls.__qualname__), ("covalence", name), name)
            for member, value in public_members(cls):
                qualname = getattr(value, "__qualname__", None)
                if qualname is not None:
                    self.assertEqual(qualname, f"{name}.{member}")
        for name, value in native_functions():
            self.assertEqual((value.__module__, value.__qualname__), ("covalence", name), name)

    def test_public_api_is_documented(self) -> None:
        self.assertTrue(covalence.__doc__, "covalence")
        documented = 0
        for name, doc in public_docs():
            self.assertTrue(doc and doc.strip(), f"{name} has no docstring")
            documented += 1
        self.assertGreater(documented, 60)

    def test_stub_docstrings_match_runtime(self) -> None:
        stub = (
            importlib.resources.files("covalence")
            .joinpath("_native.pyi")
            .read_text(encoding="utf-8")
        )
        nodes = ast.parse(stub).body
        classes = {
            node.name: node
            for node in nodes
            if isinstance(node, ast.ClassDef) and not node.name.startswith("_")
        }
        functions = {node.name: node for node in nodes if isinstance(node, ast.FunctionDef)}
        for name, value in native_functions():
            self.assertIn(name, functions)
            self.assertEqual(ast.get_docstring(functions[name]), inspect.cleandoc(value.__doc__), name)
        for name, cls in public_classes():
            if hasattr(covalence._native, name):
                self.assertIn(name, classes)
                defined = {
                    item.name
                    for item in classes[name].body
                    if isinstance(item, ast.FunctionDef)
                }
                self.assertFalse({member for member, _ in public_members(cls)} - defined, name)
        compared = 0
        for node in classes.values():
            cls = getattr(covalence._native, node.name)
            pairs = [(node.name, node, cls)]
            for item in node.body:
                if isinstance(item, ast.FunctionDef):
                    pairs.append(
                        (
                            f"{node.name}.{item.name}",
                            item,
                            inspect.getattr_static(cls, item.name),
                        )
                    )
            for name, item, value in pairs:
                if isinstance(value, types.WrapperDescriptorType) or item.name in (
                    "__init__",
                    "__new__",
                ):
                    continue  # Python's own slots, whose docs PyO3 cannot set.
                if isinstance(value, staticmethod):
                    value = value.__func__
                self.assertEqual(
                    ast.get_docstring(item), inspect.cleandoc(value.__doc__ or "") or None, name
                )
                compared += 1
        self.assertGreater(compared, 60)

    def test_config_stub_docstrings_match_runtime(self) -> None:
        stub = (
            importlib.resources.files("covalence")
            .joinpath("config.pyi")
            .read_text(encoding="utf-8")
        )
        functions = {
            node.name: node
            for node in ast.parse(stub).body
            if isinstance(node, ast.FunctionDef)
        }
        self.assertEqual(set(functions), set(covalence.config.__all__))
        for name, node in functions.items():
            self.assertEqual(
                ast.get_docstring(node),
                inspect.cleandoc(getattr(covalence.config, name).__doc__ or ""),
                f"config.{name}",
            )

    def test_examples_are_found(self) -> None:
        found = {case.name for case in doctests()}
        expected = {
            f"covalence.{name}" for name, doc in public_docs() if ">>>" in (doc or "")
        }
        self.assertEqual(found, expected | {"README.md"})


class NativeFinder(doctest.DocTestFinder):
    """`DocTestFinder`, plus the examples in native static methods and properties.

    `DocTestFinder` skips both: a PyO3 static method has no `__module__`, so
    it looks foreign, and a PyO3 property is a getset descriptor, which it does
    not visit. It finds native methods and Python members itself.
    """

    def find(self, obj, name=None, module=None, globs=None, extraglobs=None):
        tests = super().find(obj, name, module, globs, extraglobs)
        name = name or obj.__name__
        globs = vars(obj) if globs is None else globs
        for cls_name, cls in vars(obj).items():
            if not isinstance(cls, type) or cls.__module__ != obj.__name__:
                continue
            for member, value in vars(cls).items():
                if isinstance(value, staticmethod) and inspect.isbuiltin(
                    value.__func__
                ):
                    value = value.__func__
                elif not isinstance(value, types.GetSetDescriptorType):
                    continue
                qualname = f"{name}.{cls_name}.{member}"
                tests += super().find(value, qualname, False, globs, extraglobs)
        return tests


def doctests() -> list[doctest.DocTest]:
    """Examples in public native members, configuration and the package README."""
    readme = Path(__file__).resolve().parent.parent / "README.md"
    cases = NativeFinder().find(covalence)
    cases += doctest.DocTestFinder().find(covalence.config)
    cases.append(
        doctest.DocTestParser().get_doctest(
            readme.read_text(encoding="utf-8"),
            {"__file__": str(readme)},
            "README.md",
            str(readme),
            0,
        )
    )
    return [case for case in cases if case.examples]


@pytest.mark.parametrize("case", doctests(), ids=lambda case: case.name)
def test_doc_examples(case: doctest.DocTest) -> None:
    result = doctest.DocTestRunner(optionflags=doctest.ELLIPSIS).run(case)
    assert result.failed == 0
