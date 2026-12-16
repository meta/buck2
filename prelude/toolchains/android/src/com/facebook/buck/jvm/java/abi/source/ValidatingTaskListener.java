/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.java.abi.source;

import com.facebook.buck.jvm.java.abi.source.api.SourceOnlyAbiRuleInfoFactory.SourceOnlyAbiRuleInfo;
import com.facebook.buck.jvm.java.plugin.adapter.BuckJavacTask;
import com.facebook.buck.jvm.java.plugin.adapter.BuckJavacTaskProxyImpl;
import com.facebook.buck.jvm.java.plugin.adapter.PostEnterTaskListener;
import com.facebook.buck.jvm.java.plugin.api.BuckJavacTaskProxy;
import com.facebook.infer.annotation.Nullsafe;
import com.sun.source.tree.CompilationUnitTree;
import com.sun.source.util.TaskEvent;
import com.sun.source.util.TaskListener;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Objects;
import java.util.Set;
import java.util.function.Consumer;
import java.util.function.Supplier;
import javax.tools.Diagnostic;
import org.jspecify.annotations.Nullable;

/**
 * A {@link TaskListener} that is used during full compilation to validate the guesses made by
 * source-based ABI generation.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
public class ValidatingTaskListener implements TaskListener {
  private final BuckJavacTask javacTask;
  private final List<CompilationUnitTree> compilationUnits = new ArrayList<>();
  private final SourceOnlyAbiRuleInfo ruleInfo;
  private final Diagnostic.Kind messageKind;
  private final boolean inheritedMemberTypesOnly;
  private final Set<String> typesFromNonAbiProcessors;
  private final PostEnterTaskListener postEnterListener;

  private final Consumer<Runnable> untrackedReads;
  @Nullable private InterfaceValidator validator;

  public ValidatingTaskListener(
      BuckJavacTaskProxy task,
      SourceOnlyAbiRuleInfo ruleInfo,
      Supplier<Boolean> errorsExist,
      Diagnostic.Kind messageKind) {
    this(task, ruleInfo, errorsExist, messageKind, false, Collections.emptySet());
  }

  /**
   * @param typesFromNonAbiProcessors the types that annotation processors which do not affect the
   *     ABI generate in this compilation. They are not in the source-only ABI, so the bridge method
   *     check skips them and the classes nested in them.
   */
  public ValidatingTaskListener(
      BuckJavacTaskProxy task,
      SourceOnlyAbiRuleInfo ruleInfo,
      Supplier<Boolean> errorsExist,
      Diagnostic.Kind messageKind,
      boolean inheritedMemberTypesOnly,
      Set<String> typesFromNonAbiProcessors) {
    this(
        task,
        ruleInfo,
        errorsExist,
        messageKind,
        inheritedMemberTypesOnly,
        typesFromNonAbiProcessors,
        Runnable::run);
  }

  /**
   * @param untrackedReads runs the bridge method checks so that the class files they read are not
   *     recorded as used by this compilation: javac never needed them.
   */
  public ValidatingTaskListener(
      BuckJavacTaskProxy task,
      SourceOnlyAbiRuleInfo ruleInfo,
      Supplier<Boolean> errorsExist,
      Diagnostic.Kind messageKind,
      boolean inheritedMemberTypesOnly,
      Set<String> typesFromNonAbiProcessors,
      Consumer<Runnable> untrackedReads) {
    this.untrackedReads = untrackedReads;
    this.javacTask = ((BuckJavacTaskProxyImpl) task).getInner();
    this.ruleInfo = ruleInfo;
    this.messageKind = messageKind;
    this.inheritedMemberTypesOnly = inheritedMemberTypesOnly;
    this.typesFromNonAbiProcessors = typesFromNonAbiProcessors;
    this.postEnterListener =
        new PostEnterTaskListener(
            javacTask,
            ignored -> {
              if (!errorsExist.get()) {
                getValidator().validate(compilationUnits);
              }
            });
  }

  /** The classes whose bridge method check stopped on an unexpected failure and was skipped. */
  public int getBridgeCheckSkips() {
    InterfaceValidator current = validator;
    return current == null ? 0 : current.getBridgeCheckSkips();
  }

  private InterfaceValidator getValidator() {
    // We can't do this on construction, because the Task might not be fully initialized yet
    if (validator == null) {
      validator =
          new InterfaceValidator(
              messageKind,
              javacTask,
              ruleInfo,
              inheritedMemberTypesOnly,
              typesFromNonAbiProcessors,
              untrackedReads);
    }
    return Objects.requireNonNull(validator);
  }

  @Override
  public void started(TaskEvent e) {
    postEnterListener.started(e);
  }

  @Override
  public void finished(TaskEvent e) {
    if (e.getKind() == TaskEvent.Kind.PARSE) {
      compilationUnits.add(e.getCompilationUnit());
    }
    postEnterListener.finished(e);
    InterfaceValidator current = validator;
    if (current != null) {
      if (e.getKind() == TaskEvent.Kind.COMPILATION) {
        // javac has generated every class unless it stopped early: after an error, which drops the
        // checks, or after the ABI of a `source` mode compile, which this listener does not run
        // for (`Jsr199JavacInvocation`; Buck2 runs `migrating_to_source_only` targets in `source`
        // mode, see `get_abi_generation_mode` in `prelude/java/utils/java_utils.bzl`).
        current.finishBridgeChecks(true);
      }
    }
  }

  /**
   * Runs the bridge method checks still waiting. A compile runs them when javac finishes the
   * compilation; tests call this after they only enter sources. A compile that stops before javac
   * finishes drops the waiting checks: that compile failed, so no ABI is published.
   */
  public void finishBridgeChecks() {
    InterfaceValidator current = validator;
    if (current != null) {
      current.finishBridgeChecks(false);
    }
  }
}
