# Copyright 2018 The Starlark in Rust Authors.
# Copyright (c) Facebook, Inc. and its affiliates.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

# Python: python3 benchmark.py
# Rust: starlark benchmark.py

REPEAT_100M = 100000000

# Creation benchmarks allocate a closure per iteration, so they use a smaller
# repeat count to keep memory bounded.
REPEAT_10M = 10000000


def benchmark_loop():
    for _x in range(REPEAT_100M):
        pass


def benchmark_multiply():
    y = 3
    for _x in range(REPEAT_100M):
        y = y * 1
    return y


def benchmark_call_native_len():
    y = 0
    xs = []
    for _x in range(REPEAT_100M):
        y = len(xs)
    return y


def benchmark_call_native_1pos():
    y = 0
    xs = 3
    for _x in range(REPEAT_100M):
        y = abs(xs)
    return y


def op4(_x):
    pass


def benchmark_call_def_1pos():
    y = 0
    for x in range(REPEAT_100M):
        op4(x)
    return y


def op9(x) -> int:
    return x


def benchmark_call_def_return_type():
    y = 0
    for x in range(REPEAT_100M):
        y = op9(x)
    return y


def op5(_a, _b, _c, _d, _e, _f, _g, _h):
    pass


def benchmark_call_def_8pos():
    y = 0
    for x in range(REPEAT_100M):
        op5(x, x, x, x, x, x, x, x)
    return y


def op6(a):
    pass


def benchmark_call_def_1name():
    y = 0
    for x in range(REPEAT_100M):
        op6(a=x)
    return y


def op7(a, b, c, d, e, f, g, h):
    pass


def benchmark_call_def_8name():
    y = 0
    for x in range(REPEAT_100M):
        op7(a=x, b=x, c=x, d=x, e=x, f=x, g=x, h=x)
    return y


def benchmark_call_def_4pos_4name():
    y = 0
    for x in range(REPEAT_100M):
        op7(x, x, x, x, e=x, f=x, g=x, h=x)
    return y


def benchmark_create_lambda_0pos():
    f = None
    for _x in range(REPEAT_10M):
        f = lambda: 0  # noqa: E731
    return f()


def benchmark_create_lambda_2pos():
    f = None
    for _x in range(REPEAT_10M):
        f = lambda a, b: 0  # noqa: E731
    return f(1, 2)


def benchmark_create_lambda_capture1():
    f = None
    for x in range(REPEAT_10M):
        # Deliberate late binding: the benchmark measures closure capture,
        # and f() only runs after the loop.
        f = lambda: x  # noqa: B023, E731
    return f()


def benchmark_create_def_2default():
    f = None
    for x in range(REPEAT_10M):

        def op8(a=x, b=x):
            return a

        f = op8
    return f()


def benchmark_unpack_tuple2():
    t = (1, 2)
    y = 0
    for _x in range(REPEAT_100M):
        a, b = t
        y = a + b
    return y


def benchmark_unpack_tuple4():
    t = (1, 2, 3, 4)
    y = 0
    for _x in range(REPEAT_100M):
        a, b, c, d = t
        y = a + b + c + d
    return y


def benchmark_unpack_list2():
    t = [1, 2]
    y = 0
    for _x in range(REPEAT_100M):
        a, b = t
        y = a + b
    return y


def benchmark_unpack_nested():
    t = (1, (2, 3))
    y = 0
    for _x in range(REPEAT_100M):
        a, (b, c) = t
        y = a + b + c
    return y


def benchmark_unpack_index_target():
    t = (1, 2)
    xs = [0]
    y = 0
    for _x in range(REPEAT_100M):
        a, xs[0] = t
        y = a
    return y + xs[0]


def benchmark_for_unpack_tuple2():
    pairs = [(x, x) for x in range(1000)]
    y = 0
    for _x in range(REPEAT_100M // 1000):
        for a, b in pairs:
            y = a + b
    return y


def benchmark_for_unpack_nested():
    items = [(x, (x, x)) for x in range(1000)]
    y = 0
    for _x in range(REPEAT_100M // 1000):
        for a, (b, c) in items:
            y = a + b + c
    return y


def benchmark_for_dict_items():
    d = {x: x for x in range(1000)}
    y = 0
    for _x in range(REPEAT_100M // 1000):
        for k, v in d.items():
            y = k + v
    return y


def benchmark_assign_tuple_literal_swap():
    a = 1
    b = 2
    for _x in range(REPEAT_100M):
        a, b = b, a
    return a + b


def benchmark_assign_tuple_literal_calls():
    xs = [1]
    a = 0
    b = 0
    for _x in range(REPEAT_100M):
        a, b = len(xs), len(xs)
    return a + b


print(benchmark_call_def_1name())
