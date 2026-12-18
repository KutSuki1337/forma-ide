#!/usr/bin/env python3
# Первый комментарий )
# Второй комментарий [
"""A docstring, not real code:
def imaginary(): pass
"""
class Окно(
    object,
):
    async def рисуй(
        self,
        шаг: int,
    ):
        if шаг:
            data = [
                {"paren": "("},
                3,
            ]
            return r"""first # not a comment
中 still a string
end"""
        else:
            return None
    # class-level trailing comment!
    # same-level trailing comment.

match 3:
    case 0:
        pass
    case _: pass

try:
    pass
except ValueError:
    print(")")
finally:
    print("all done")
