import wit

@wit.guest
class Calculator(wit.WorldExports):
    def add(self, a: int, b: int) -> int:
        return a + b

    def subtract(self, a: int, b: int) -> int:
        return a - b
