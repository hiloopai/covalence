"""Store and stream files as ordered lists of independently verifiable CAS blocks."""

from ._native import ChunkedFile

__all__ = ["ChunkedFile"]
