Values
======

.. currentmodule:: covalence

The Covalence DASL wire contract accepts at most 126 levels of nesting
in DRISL. Count each list or map on the deepest path through the value,
including empty containers. A scalar has depth 0, and ``[]`` and ``{}``
have depth 1. :meth:`Value.decode` accepts otherwise valid input at depth 126.
At depth 127, Python reports the codec's ``TooDeep`` error as ``ValueError``.

.. autoclass:: Value
