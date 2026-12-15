%% Copyright (c) Meta Platforms, Inc. and affiliates.
%%
%% This source code is licensed under both the MIT license found in the
%% LICENSE-MIT file in the root directory of this source tree and the Apache
%% License, Version 2.0 found in the LICENSE-APACHE file in the root directory
%% of this source tree.

%% @format
-module(start_line_anno_SUITE).

-export([all/0, good_one/1, zero_line/1]).

all() ->
    [good_one, zero_line].

good_one(X) ->
    X.

-file("start_line_anno_SUITE.erl", 0).
zero_line(X) ->
    X.
