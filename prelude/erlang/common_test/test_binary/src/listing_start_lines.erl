%% Copyright (c) Meta Platforms, Inc. and affiliates.
%%
%% This source code is licensed under both the MIT license found in the
%% LICENSE-MIT file in the root directory of this source tree and the Apache
%% License, Version 2.0 found in the LICENSE-APACHE file in the root directory
%% of this source tree.

%% @format
-module(listing_start_lines).

-compile(warn_missing_spec_all).

-export([start_lines_for_suite_beam/3]).
-export_type([start_lines/0]).

-type start_lines() :: #{mfa() => non_neg_integer()}.

-doc """
Resolves zero-based source start lines for Common Test breakpoints from the
suite beam's debug info.

Both inputs are binaries: `Beam` is the suite beam path and `SuiteSourcePath`
is the reported source file. Only functions the beam attributes to that file
are used; anything unresolvable (missing beam, stripped debug info, another
module or file) is omitted, so callers keep filename-only output.
""".
-spec start_lines_for_suite_beam(Beam, SuiteSourcePath, Breakpoints) -> start_lines() when
    Beam :: binary(),
    SuiteSourcePath :: binary(),
    Breakpoints :: [mfa()].
start_lines_for_suite_beam(_, _, []) ->
    #{};
start_lines_for_suite_beam(Beam, SuiteSourcePath, Breakpoints) ->
    case read_abstract_forms(Beam) of
        {ok, {BeamModule, HasFileAttrs, FunLines}} ->
            ExpectedBase = filename:basename(SuiteSourcePath),
            lists:foldl(
                fun({M, F, A} = MFA, Acc) ->
                    case M =:= BeamModule of
                        false ->
                            Acc;
                        true ->
                            case maps:find({F, A}, FunLines) of
                                {ok, {Start, FileBase}} ->
                                    case from_reported_file(HasFileAttrs, FileBase, ExpectedBase) of
                                        true -> Acc#{MFA => Start};
                                        false -> Acc
                                    end;
                                error ->
                                    Acc
                            end
                    end
                end,
                #{},
                Breakpoints
            );
        error ->
            #{}
    end.

-spec from_reported_file(HasFileAttrs, FileBase, ExpectedBase) -> boolean() when
    HasFileAttrs :: boolean(),
    FileBase :: binary() | undefined,
    ExpectedBase :: binary().
from_reported_file(false, _, _) ->
    true;
from_reported_file(true, FileBase, ExpectedBase) ->
    FileBase =/= undefined andalso FileBase =:= ExpectedBase.

-spec read_abstract_forms(Beam) ->
    {ok, {module(), boolean(), #{{atom(), arity()} => {non_neg_integer(), binary() | undefined}}}} | error
when
    Beam :: binary().
read_abstract_forms(Beam) ->
    case unicode:characters_to_list(Beam) of
        Path when is_list(Path) ->
            case beam_lib:chunks(Path, [abstract_code]) of
                {ok, {BeamModule, [{abstract_code, {raw_abstract_v1, Forms}}]}} when is_list(Forms) ->
                    {HasFileAttrs, FunLines} = collect_function_starts(Forms),
                    {ok, {BeamModule, HasFileAttrs, FunLines}};
                _ ->
                    error
            end;
        _ ->
            error
    end.

-spec collect_function_starts(Forms) ->
    {boolean(), #{{atom(), arity()} => {non_neg_integer(), binary() | undefined}}}
when
    Forms :: [erl_parse:abstract_form()].
collect_function_starts(Forms) ->
    {HasFileAttrs, _, FunLines, _} = lists:foldl(
        fun
            ({attribute, _, file, {AttrPath, _}}, {_, _, FunLines, Seen}) ->
                Base =
                    case is_list(AttrPath) of
                        true -> attr_base(AttrPath);
                        false -> undefined
                    end,
                {true, Base, FunLines, Seen};
            ({function, Anno, F, A, _}, {HasFileAttrs, Cur, FunLines, Seen}) ->
                case {maps:is_key({F, A}, Seen), function_start(Anno)} of
                    {false, {ok, Start}} ->
                        {HasFileAttrs, Cur, FunLines#{{F, A} => {Start, Cur}}, Seen#{{F, A} => true}};
                    _ ->
                        {HasFileAttrs, Cur, FunLines, Seen}
                end;
            (_, Acc) ->
                Acc
        end,
        {false, undefined, #{}, #{}},
        Forms
    ),
    {HasFileAttrs, FunLines}.

-spec function_start(Anno) -> {ok, non_neg_integer()} | error when Anno :: erl_anno:anno().
function_start(Anno) ->
    case erl_anno:line(Anno) of
        Line when is_integer(Line), Line >= 1 -> {ok, Line - 1};
        _ -> error
    end.

-spec attr_base(Path) -> binary() | undefined when Path :: file:filename().
attr_base(Path) ->
    case unicode:characters_to_binary(filename:basename(Path)) of
        Base when is_binary(Base) -> Base;
        _ -> undefined
    end.
