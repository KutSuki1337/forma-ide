"""A string, not a declaration: def phantom(): pass"""
import a_module_that_must_never_be_loaded

цвет = "def нет(): pass"

@decorator("class Fake: pass")
class Окно:
    ширина: int = 1

    async def рисуй(self, шаг: int):
        if шаг:
            def поколение():
                return "ok"
            return поколение()
        return None

if True:
    def рисуй():
        return 2

try:
    raise RuntimeError("The analyzer must not run this file.")
except Exception:
    class Запас: pass
