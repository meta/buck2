%% Copyright (c) Meta Platforms, Inc. and affiliates.
%%
%% This source code is licensed under both the MIT license found in the
%% LICENSE-MIT file in the root directory of this source tree and the Apache
%% License, Version 2.0 found in the LICENSE-APACHE file in the root directory
%% of this source tree.

%% @format
-module(start_line_beam_SUITE).
-export([all/0, macro_multi/1, plain_one/1]).

% elp:ignore WA003 (better_assertions) - Open Source
-include_lib("stdlib/include/assert.hrl").

-define(CHECK, done).

all() ->
    [macro_multi, plain_one].

macro_multi(X) when is_list(X); X =:= ?CHECK ->
    ?assertEqual(ok, X),
    X.

plain_one(0) ->
    zero;
plain_one(X) ->
    X.
