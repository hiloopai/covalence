"""Index ordered events and the latest link per subject in one Prolly map."""

from ._native import EventIndex, MissingEventError, event_key, subject_key

__all__ = ["EventIndex", "MissingEventError", "event_key", "subject_key"]
