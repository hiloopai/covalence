"""Images: the recipes that describe them, and the builds that make them once."""

import typing

from . import Cid, IntegrityError
from ._native import (
    Build,
    BuilderUnavailableError,
    BuildFailedError,
    BuildKit,
    UnsupportedRecipeError,
    pin_image,
    store_recipe,
)
from .cas import CasClient, get_typed, put_typed
from .refs import RefConflictError, Refs

__all__ = [
    "Build",
    "BuildFailedError",
    "BuildKit",
    "Builder",
    "BuilderUnavailableError",
    "Builds",
    "UnsupportedRecipeError",
    "pin_image",
    "store_recipe",
]


class Builder(typing.Protocol):
    """Turns a stored recipe into an image in a registry.

    A builder keeps nothing that a caller has to track. It can run anywhere, and
    any number of them can build the same recipe.
    """

    def build(self, store: CasClient, recipe: Cid, /) -> Build:
        """Build a stored recipe, push the image and say where it is.

        Repeating the call is safe. Raise UnsupportedRecipeError rather than
        ignore something that the recipe asks for.
        """
        ...


class Builds:
    """Builds each recipe once, and remembers the image.

    There is no state for a build that is running or that failed. A recipe has a
    build, which never changes, or it has none.

    - The key is the recipe's CID, which covers every declared input. Change an
      input to build again, for example a build argument that holds a date.
    - The build of a recipe is the ref prefix + str(recipe). Give each group of
      callers that may share images a prefix of its own.
    - Whoever can write these refs chooses the images that others run.
    """

    def __init__(self, store: CasClient, refs: Refs, prefix: str) -> None:
        self._store = store
        self._refs = refs
        self._prefix = prefix

    def find(self, recipe: Cid) -> Build | None:
        """Return the build of a recipe, or None if it has none yet."""
        head = self._refs.get(self._name(recipe))
        return None if head is None else self._load(recipe, head.root)

    def ensure(self, recipe: Cid, builder: Builder) -> Build:
        """Return the build of a recipe, made with builder if it has none yet.

        Callers that race can each run the builder. The first to finish decides,
        and all of them return its build. A build that fails leaves nothing
        behind, so the caller decides whether to try again.
        """
        if (build := self.find(recipe)) is not None:
            return build
        build = _check(recipe, builder.build(self._store, recipe))
        try:
            self._refs.create(self._name(recipe), put_typed(self._store, build))
        except RefConflictError as error:
            if error.current is None:
                raise
            return self._load(recipe, error.current.root)
        return build

    def _load(self, recipe: Cid, root: Cid) -> Build:
        build = get_typed(self._store, root, Build)
        if build is None:
            raise IntegrityError("the store does not have the record of the build")
        return _check(recipe, build)

    def _name(self, recipe: Cid) -> str:
        return f"{self._prefix}{recipe}"


def _check(recipe: Cid, build: Build) -> Build:
    if build.recipe != recipe:
        raise IntegrityError("the build is of another recipe")
    return build
