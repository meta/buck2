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

import com.facebook.buck.jvm.java.abi.source.CompletionSimulator.CompletedType;
import com.facebook.buck.jvm.java.abi.source.TreeBackedTypeResolutionSimulator.TreeBackedResolvedType;
import com.facebook.buck.jvm.java.abi.source.api.SourceOnlyAbiRuleInfoFactory.SourceOnlyAbiRuleInfo;
import com.facebook.buck.jvm.java.plugin.adapter.BuckJavacTask;
import com.facebook.infer.annotation.Nullsafe;
import com.sun.source.tree.AnnotationTree;
import com.sun.source.tree.ClassTree;
import com.sun.source.tree.CompilationUnitTree;
import com.sun.source.tree.IdentifierTree;
import com.sun.source.tree.ImportTree;
import com.sun.source.tree.LineMap;
import com.sun.source.tree.MemberSelectTree;
import com.sun.source.tree.MethodTree;
import com.sun.source.tree.Scope;
import com.sun.source.tree.Tree;
import com.sun.source.tree.VariableTree;
import com.sun.source.util.JavacTask;
import com.sun.source.util.TreePath;
import com.sun.source.util.TreePathScanner;
import com.sun.source.util.Trees;
import com.sun.tools.javac.api.BasicJavacTask;
import com.sun.tools.javac.util.Context;
import com.sun.tools.javac.util.Log;
import java.lang.annotation.Retention;
import java.lang.annotation.RetentionPolicy;
import java.util.AbstractMap;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Deque;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Set;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.function.Consumer;
import java.util.logging.Level;
import java.util.logging.Logger;
import java.util.stream.Collectors;
import javax.lang.model.element.Element;
import javax.lang.model.element.ElementKind;
import javax.lang.model.element.Modifier;
import javax.lang.model.element.Name;
import javax.lang.model.element.NestingKind;
import javax.lang.model.element.PackageElement;
import javax.lang.model.element.QualifiedNameable;
import javax.lang.model.element.TypeElement;
import javax.lang.model.element.VariableElement;
import javax.lang.model.type.DeclaredType;
import javax.lang.model.type.TypeKind;
import javax.lang.model.type.TypeMirror;
import javax.lang.model.util.ElementFilter;
import javax.lang.model.util.Elements;
import javax.lang.model.util.Types;
import javax.tools.Diagnostic;
import org.jspecify.annotations.Nullable;

/**
 * Validates the type and compile-time-constant references in the non-private interface of classes
 * being compiled in the current compilation run, ensuring that they are compatible with correctly
 * generating ABIs from source. When generating ABIs from source, we may be missing some (or most)
 * dependencies.
 *
 * <p>In order to be compatible, type references to missing classes in the non-private interface of
 * a class being compiled must be one of the following:
 *
 * <ul>
 *   <li>The fully-qualified name of the type
 *   <li>The simple name of a type that appears in an import statement
 *   <li>The simple name of a top-level type in the same package as the type being compiled
 * </ul>
 *
 * <p>In order to be compatible, compile-time constants in missing classes may not be referenced
 * from the non-private interface of a class being compiled.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
class InterfaceValidator {
  private final Elements elements;
  private static final Logger LOG = Logger.getLogger(InterfaceValidator.class.getName());

  private final Diagnostic.Kind messageKind;
  private final Types types;
  private final Trees trees;
  private final SourceOnlyAbiRuleInfo ruleInfo;
  private final FileManagerSimulator fileManager;
  private final CompilerTypeResolutionSimulator compilerResolver;
  private final boolean reducedClasspathChecksOnly;
  private final Set<String> typesFromNonAbiProcessors;
  private final BridgeCheckSkips bridgeCheckSkips = new BridgeCheckSkips();
  private final DeferredBridgeChecks bridgeChecks;

  /** Makes reading javac's log fail when the validator is created, for tests. */
  static volatile boolean javacLogFailureForTesting = false;

  /** Makes the bridge method checks find no way to drop javac's diagnostics, for tests. */
  static volatile boolean discardUnavailableForTesting = false;

  /** Runs inside the bridge method check of each class, so tests can make the check throw. */
  @Nullable static volatile Consumer<TypeElement> bridgeCheckFaultForTesting = null;

  public InterfaceValidator(
      Diagnostic.Kind messageKind, BuckJavacTask task, SourceOnlyAbiRuleInfo ruleInfo) {
    this(messageKind, task, ruleInfo, false, Collections.emptySet());
  }

  public InterfaceValidator(
      Diagnostic.Kind messageKind,
      BuckJavacTask task,
      SourceOnlyAbiRuleInfo ruleInfo,
      boolean reducedClasspathChecksOnly,
      Set<String> typesFromNonAbiProcessors) {
    this(
        messageKind,
        task,
        ruleInfo,
        reducedClasspathChecksOnly,
        typesFromNonAbiProcessors,
        Runnable::run);
  }

  /**
   * @param untrackedReads runs the bridge method checks so that the class files they read are not
   *     recorded as used by this compilation.
   */
  public InterfaceValidator(
      Diagnostic.Kind messageKind,
      BuckJavacTask task,
      SourceOnlyAbiRuleInfo ruleInfo,
      boolean reducedClasspathChecksOnly,
      Set<String> typesFromNonAbiProcessors,
      Consumer<Runnable> untrackedReads) {
    this.messageKind = messageKind;
    this.reducedClasspathChecksOnly = reducedClasspathChecksOnly;
    this.typesFromNonAbiProcessors = typesFromNonAbiProcessors;
    trees = task.getTrees();
    types = task.getTypes();
    elements = task.getElements();
    this.ruleInfo = ruleInfo;
    fileManager = new FileManagerSimulator(elements, trees, ruleInfo);
    compilerResolver = new CompilerTypeResolutionSimulator(trees, fileManager);
    Log javacLog = null;
    String noLogReason = "no javac log to drop diagnostics into";
    try {
      if (javacLogFailureForTesting) {
        throw new LinkageError("simulated");
      }
      JavacTask compilerTask = task.getWrappedTask();
      if (compilerTask instanceof BasicJavacTask) {
        Context context = ((BasicJavacTask) compilerTask).getContext();
        if (context != null) {
          javacLog = Log.instance(context);
        }
      }
    } catch (LinkageError | RuntimeException e) {
      // Another javac's internals: without its log, the bridge checks do not run.
      javacLog = null;
      noLogReason = e.getClass().getName();
    }
    bridgeChecks =
        new DeferredBridgeChecks(javacLog, noLogReason, bridgeCheckSkips, untrackedReads);
  }

  public void validate(List<? extends CompilationUnitTree> compilationUnits) {
    InterfaceScanner interfaceScanner = new InterfaceScanner(trees, reducedClasspathChecksOnly);
    for (CompilationUnitTree compilationUnit : compilationUnits) {
      ValidatingListener listener =
          new ValidatingListener(
              messageKind,
              elements,
              types,
              trees,
              ruleInfo,
              fileManager,
              compilerResolver,
              compilationUnit,
              reducedClasspathChecksOnly,
              typesFromNonAbiProcessors,
              bridgeCheckSkips,
              bridgeChecks);
      interfaceScanner.findReferences(compilationUnit, listener);
      listener.reportStarImports();
    }
  }

  /**
   * Runs the bridge method checks once javac has finished the compilation, and reports the skipped
   * classes. Bridge computation reads class files javac may never need, and reading one can make
   * javac warn, which fails a compile with {@code -Werror}. Run after every read javac makes
   * itself, the checks can only read what javac never needed, so what javac reports while they run
   * is dropped without changing the compile's result.
   */
  public void finishBridgeChecks() {
    bridgeChecks.runAll();
    bridgeCheckSkips.report(trees);
  }

  /** The bridge method checks waiting for javac to finish the compilation. */
  private static class DeferredBridgeChecks {
    @Nullable private final Log log;
    private final String noLogReason;
    private final BridgeCheckSkips skips;
    private final List<Map.Entry<TreePath, Runnable>> pending = new ArrayList<>();
    private final List<Runnable> notes = new ArrayList<>();

    private final Consumer<Runnable> untrackedReads;

    DeferredBridgeChecks(
        @Nullable Log log,
        String noLogReason,
        BridgeCheckSkips skips,
        Consumer<Runnable> untrackedReads) {
      this.untrackedReads = untrackedReads;
      this.log = log;
      this.noLogReason = noLogReason;
      this.skips = skips;
    }

    void defer(TreePath path, Runnable check) {
      pending.add(new AbstractMap.SimpleImmutableEntry<>(path, check));
    }

    void note(Runnable note) {
      notes.add(note);
    }

    void runAll() {
      if (pending.isEmpty()) {
        return;
      }
      List<Map.Entry<TreePath, Runnable>> checks = new ArrayList<>(pending);
      pending.clear();
      Log currentLog = discardUnavailableForTesting ? null : log;
      // Without a way to drop what javac reports while they run, the checks do not run.
      if (currentLog == null) {
        skips.recordNotRun(
            checks.get(0).getKey(),
            discardUnavailableForTesting ? "no javac log to drop diagnostics into" : noLogReason);
        return;
      }
      Log.DiagnosticHandler discard;
      try {
        // javac 21 declares the handler static, taking the log; later javac nests it in the log.
        // Either way its constructor takes the log, and constructing it installs it.
        discard =
            Log.DiscardDiagnosticHandler.class
                .getDeclaredConstructor(Log.class)
                .newInstance(currentLog);
      } catch (ReflectiveOperationException | RuntimeException | LinkageError e) {
        skips.recordNotRun(checks.get(0).getKey(), e.getClass().getName());
        return;
      }
      try {
        untrackedReads.accept(
            () -> {
              for (Map.Entry<TreePath, Runnable> check : checks) {
                check.getValue().run();
              }
            });
      } finally {
        currentLog.popDiagnosticHandler(discard);
      }
      List<Runnable> toReport = new ArrayList<>(notes);
      notes.clear();
      for (Runnable note : toReport) {
        note.run();
      }
    }
  }

  /** The classes whose bridge method check stopped on an unexpected failure and was skipped. */
  public int getBridgeCheckSkips() {
    return bridgeCheckSkips.count;
  }

  /**
   * The classes whose bridge method check failed unexpectedly in this compilation. They are
   * reported in one note, so a failure that disables the check shows in every compile log.
   */
  private static class BridgeCheckSkips {
    private int count;
    @Nullable private String firstType;
    @Nullable private String firstFailure;
    @Nullable private TreePath firstPath;
    @Nullable private String notRunReason;
    @Nullable private TreePath notRunPath;

    void record(TypeElement type, TreePath path, Throwable failure) {
      if (count++ == 0) {
        firstType = type.getQualifiedName().toString();
        firstFailure = failure.getClass().getName();
        firstPath = path;
      }
      LOG.log(Level.FINE, "Skipped the bridge method check of " + type.getQualifiedName(), failure);
    }

    void recordNotRun(TreePath path, String reason) {
      notRunReason = reason;
      notRunPath = path;
    }

    void report(Trees trees) {
      TreePath notRun = notRunPath;
      if (notRun != null) {
        trees.printMessage(
            Diagnostic.Kind.NOTE,
            "Bridge method check did not run: " + notRunReason,
            notRun.getLeaf(),
            notRun.getCompilationUnit());
        return;
      }
      TreePath path = firstPath;
      if (count == 0 || path == null) {
        return;
      }
      trees.printMessage(
          Diagnostic.Kind.NOTE,
          String.format(
              "Bridge method check skipped %d classes: %s: %s", count, firstType, firstFailure),
          path.getLeaf(),
          path.getCompilationUnit());
    }
  }

  private static class ValidatingListener implements InterfaceScanner.Listener {
    private final Diagnostic.Kind messageKind;
    private final Elements elements;
    private final Trees trees;
    private final SourceOnlyAbiRuleInfo ruleInfo;
    private final TreeBackedTypeResolutionSimulator treeBackedResolver;
    private final FileManagerSimulator fileManager;
    private final CompletionSimulator completer;
    private final CompilerTypeResolutionSimulator compilerResolver;
    private final ImportsTracker imports;
    private final boolean reducedClasspathChecksOnly;
    private final Set<String> typesFromNonAbiProcessors;
    private final BridgeCheckSkips bridgeCheckSkips;
    private final DeferredBridgeChecks bridgeChecks;
    private final Map<TypeElement, Set<TypeElement>> exposedSupertypes = new HashMap<>();
    private final Map<CompilationUnitTree, UnitImports> importsByUnit = new HashMap<>();
    private final CompilationUnitTree compilationUnit;
    private final PackageElement enclosingPackage;
    private final Map<TypeElement, TreePath> staticStarImports = new HashMap<>();
    private final Map<Tree, StarImport> starImports = new LinkedHashMap<>();
    private final Map<Tree, Shadowing> shadowings = new LinkedHashMap<>();
    private final Map<TypeElement, Shadowing> implicitShadowings = new LinkedHashMap<>();

    public ValidatingListener(
        Diagnostic.Kind messageKind,
        Elements elements,
        Types types,
        Trees trees,
        SourceOnlyAbiRuleInfo ruleInfo,
        FileManagerSimulator fileManager,
        CompilerTypeResolutionSimulator compilerResolver,
        CompilationUnitTree compilationUnit,
        boolean reducedClasspathChecksOnly,
        Set<String> typesFromNonAbiProcessors,
        BridgeCheckSkips bridgeCheckSkips,
        DeferredBridgeChecks bridgeChecks) {
      this.messageKind = messageKind;
      this.reducedClasspathChecksOnly = reducedClasspathChecksOnly;
      this.typesFromNonAbiProcessors = typesFromNonAbiProcessors;
      this.bridgeCheckSkips = bridgeCheckSkips;
      this.bridgeChecks = bridgeChecks;
      this.trees = trees;
      this.elements = elements;
      this.ruleInfo = ruleInfo;
      this.fileManager = fileManager;
      this.compilerResolver = compilerResolver;
      completer = new CompletionSimulator(fileManager);
      this.compilationUnit = compilationUnit;
      enclosingPackage =
          (PackageElement) Objects.requireNonNull(trees.getElement(new TreePath(compilationUnit)));
      imports = new ImportsTracker(elements, types, enclosingPackage);
      treeBackedResolver = new TreeBackedTypeResolutionSimulator(elements, trees, compilationUnit);
    }

    @Override
    public void onTypeDeclared(TypeElement type, TreePath path) {
      if (reducedClasspathChecksOnly) {
        bridgeChecks.defer(path, () -> checkBridgeInputs(type, path));
        return;
      }
      ClassTree classTree = (ClassTree) path.getLeaf();

      // The compiler can handle superclasses and interfaces that are outright missing
      // (because it is possible for those to be generated by annotation processors).
      // However, if a superclass or interface is present, the compiler expects
      // the entire class hierarchy of that class/interface to also be present, and
      // gives a sketchy error if they are missing.
      Tree extendsClause = classTree.getExtendsClause();
      if (extendsClause != null) {
        ensureAbsentOrComplete(type.getSuperclass(), new TreePath(path, extendsClause));
      }

      List<? extends Tree> implementsClause = classTree.getImplementsClause();
      if (implementsClause != null) {
        List<? extends TypeMirror> interfaces = type.getInterfaces();
        for (int i = 0; i < implementsClause.size(); i++) {
          ensureAbsentOrComplete(interfaces.get(i), new TreePath(path, implementsClause.get(i)));
        }
      }
    }

    private void checkBridgeInputs(TypeElement type, TreePath path) {
      // The check only reports, so an unexpected failure on one class must never fail the compile:
      // the class is skipped and counted.
      try {
        Consumer<TypeElement> fault = bridgeCheckFaultForTesting;
        if (fault != null) {
          fault.accept(type);
        }
      } catch (RuntimeException | StackOverflowError | LinkageError | AssertionError e) {
        // This includes javac's completion failure for a class file the check reads but the
        // compile never needs: escaping a task listener, it would fail a compile javac passes.
        bridgeCheckSkips.record(type, path, e);
      }
    }

    private void ensureAbsentOrComplete(TypeMirror typeMirror, TreePath path) {
      if (typeMirror.getKind() != TypeKind.DECLARED) {
        return;
      }

      DeclaredType declaredType = (DeclaredType) typeMirror;
      TypeElement typeElement = (TypeElement) declaredType.asElement();
      CompletedType completedType = Objects.requireNonNull(completer.complete(typeElement, true));

      switch (completedType.kind) {
        case COMPLETED_TYPE:
        case PARTIALLY_COMPLETED_TYPE:
        case ERROR_TYPE:
          // These are all fine
          break;
        case CRASH:
          reportMissingDeps(completedType, path);
          break;
      }
    }

    public void reportMissingDeps(CompletedType type, TreePath path) {
      // TODO: Different message based on kind.
      trees.printMessage(
          messageKind,
          String.format(
              "Source-only ABI generation requires that this type be unavailable, or that all of"
                  + " its superclasses/interfaces be available.\n"
                  + "To fix, add the following rules to source_only_abi_deps in %s: %s",
              ruleInfo.getRuleName(),
              type.getMissingDependencies().stream().sorted().collect(Collectors.joining(", "))),
          path.getLeaf(),
          path.getCompilationUnit());
    }

    public void reportMissingDeps(ResolvedType type, TreePath path) {
      trees.printMessage(
          messageKind,
          String.format(
              "Source-only ABI generation requires that this type be unavailable, or that all of"
                  + " its superclasses/interfaces be available.\n"
                  + "To fix, add the following rules to source_only_abi_deps in %s: %s",
              ruleInfo.getRuleName(),
              type.missingDependencies.stream().sorted().collect(Collectors.joining(", "))),
          path.getLeaf(),
          path.getCompilationUnit());
    }

    @Override
    public void onImport(
        boolean isStatic,
        boolean isStarImport,
        TreePath leafmostElementPath,
        QualifiedNameable leafmostElement,
        @Nullable Name memberName) {
      if (!reducedClasspathChecksOnly && leafmostElement.getKind() != ElementKind.PACKAGE) {
        if (isStatic) {
          CompletedType completedType = completer.complete(leafmostElement, true);
          if (completedType != null
              && (completedType.kind == CompletedTypeKind.CRASH
                  || completedType.kind == CompletedTypeKind.PARTIALLY_COMPLETED_TYPE)) {
            reportMissingDeps(completedType, leafmostElementPath);
          }
        } else {
          ResolvedType compilerResolvedType = compilerResolver.resolve(leafmostElementPath);
          if (compilerResolvedType != null) {
            switch (compilerResolvedType.kind) {
              case CRASH:
                reportMissingDeps(compilerResolvedType, leafmostElementPath);
                break;
              case RESOLVED_TYPE:
                // Nothing to do; it would resolve fine
                break;
              // $CASES-OMITTED$
              default:
                {
                  TreeBackedResolvedType treeBackedResolvedType =
                      treeBackedResolver.resolve(leafmostElementPath);
                  if (!treeBackedResolvedType.isCorrect()) {
                    if (treeBackedResolvedType.isCorrectable()) {
                      treeBackedResolvedType.reportErrors(messageKind);
                    } else {
                      reportMissingDeps(compilerResolvedType, leafmostElementPath);
                    }
                  }
                }
                break;
            }
          }
        }
      }

      if (!isStatic) {
        if (!isStarImport) {
          imports.importType((TypeElement) leafmostElement, leafmostElementPath);
        } else {
          imports.importMembers(leafmostElement, leafmostElementPath);
        }
      } else if (!isStarImport) {
        imports.importStatic((TypeElement) leafmostElement, Objects.requireNonNull(memberName));
      } else {
        imports.importStaticMembers((TypeElement) leafmostElement);
        staticStarImports.putIfAbsent((TypeElement) leafmostElement, leafmostElementPath);
      }
    }

    private boolean isInDiscardedSourceAnnotation(TreePath path) {
      for (TreePath current = path;
          current.getParentPath() != null;
          current = current.getParentPath()) {
        if (!(current.getLeaf() instanceof AnnotationTree)) {
          continue;
        }
        AnnotationTree annotation = (AnnotationTree) current.getLeaf();
        // Annotation values and defaults are emitted regardless of their own retention.
        switch (current.getParentPath().getLeaf().getKind()) {
          case MODIFIERS:
          case ANNOTATED_TYPE:
          case TYPE_PARAMETER:
          case COMPILATION_UNIT:
          case PACKAGE:
            Element element =
                trees.getElement(new TreePath(current, annotation.getAnnotationType()));
            if (element == null || element.getKind() != ElementKind.ANNOTATION_TYPE) {
              return false;
            }
            Retention retention = element.getAnnotation(Retention.class);
            return retention != null && retention.value() == RetentionPolicy.SOURCE;
          default:
            break;
        }
      }
      return false;
    }

    @Override
    public void onTypeReferenceFound(
        TypeElement canonicalTypeElement, TreePath path, Element referencingElement) {
      if (reducedClasspathChecksOnly) {
        Tree.Kind kind = path.getLeaf().getKind();
        if ((kind != Tree.Kind.IDENTIFIER && kind != Tree.Kind.MEMBER_SELECT)
            || isInDiscardedSourceAnnotation(path)
            || isOutsideAbi(referencingElement)
            || !isReachableFromOutside(referencingElement)) {
          return;
        }
      }
      compilerResolver.setImports(imports);
      treeBackedResolver.setImports(imports);
      ResolvedType compilerResolvedType = compilerResolver.resolve(path);

      if (reducedClasspathChecksOnly) {
        if (!compilerResolvedType.missingMemberSupertypes.isEmpty()) {
          trees.printMessage(
              messageKind,
              inheritedMemberTypeMessage(
                  canonicalTypeElement, path, compilerResolvedType.missingMemberSupertypes),
              path.getLeaf(),
              path.getCompilationUnit());
        } else {
          recordStarImportSupplying(path);
        }
        return;
      }

      if (compilerResolvedType.kind != ResolvedTypeKind.RESOLVED_TYPE) {
        TreeBackedResolvedType treeBackedResolvedType = treeBackedResolver.resolve(path);
        if (!treeBackedResolvedType.isCorrect()) {
          if (treeBackedResolvedType.isCorrectable()) {
            treeBackedResolvedType.reportErrors(messageKind);
          } else {
            reportMissingDeps(compilerResolvedType, path);
          }
        }
      }
    }

    /**
     * Records the on-demand import that alone supplies the type named by the simple name at {@code
     * path}, when source-only ABI generation cannot find the type's class on the reduced classpath.
     * There, nothing binds the name to the import's type, so the ABI names a class of this file's
     * package instead. A single-type import, a top-level class of the file's package or a class the
     * file declares binds the name first; javac resolves the name to that class, which no on-demand
     * import supplies, and {@link #recordOnDemandImportShadowing} checks a class of the package.
     */
    private void recordStarImportSupplying(TreePath path) {
      // A qualified name `Bar.Nested` resolves through its leftmost identifier. The compile's
      // attributed symbol for that identifier tells a type (checked like a simple name) from a
      // package (a fully qualified name, which needs no import).
      TreePath head = path;
      while (head.getLeaf().getKind() == Tree.Kind.MEMBER_SELECT) {
        head = new TreePath(head, ((MemberSelectTree) head.getLeaf()).getExpression());
      }
      if (head.getLeaf().getKind() != Tree.Kind.IDENTIFIER) {
        return;
      }
      Element element = trees.getElement(head);
      if (!(element instanceof TypeElement)) {
        return;
      }
      TypeElement type = (TypeElement) element;
      if (imports.isSingleTypeImported(type)) {
        return;
      }
      if (type.getEnclosingElement() == enclosingPackage) {
        recordOnDemandImportShadowing(head, type);
        return;
      }
      TreePath importPath = imports.getOnDemandImportLocation(type);
      if (importPath == null) {
        TypeElement container = imports.getOnDemandStaticImportContainer(type);
        if (container == null || container != type.getEnclosingElement()) {
          return;
        }
        importPath = staticStarImports.get(container);
        if (importPath == null) {
          return;
        }
      }
      if (isAvailableToSourceOnlyAbi(type)) {
        return;
      }
      TreePath location = importPath;
      StarImport starImport =
          starImports.computeIfAbsent(location.getLeaf(), leaf -> new StarImport(location));
      starImport.types.add(type.getQualifiedName().toString());
      if (isGeneratedByNonAbiProcessor(type)) {
        starImport.typesFromNonAbiProcessors.add(type.getQualifiedName().toString());
      }
    }

    /**
     * Whether source-only ABI generation finds {@code type}: the reduced classpath or this
     * compilation provides it, and no annotation processor that does not affect the ABI generates
     * it. Source-only ABI generation does not run those processors.
     */
    private boolean isAvailableToSourceOnlyAbi(TypeElement type) {
      return fileManager.typeWillBeAvailable(type) && !isGeneratedByNonAbiProcessor(type);
    }

    /**
     * Whether an annotation processor that does not affect the ABI generates {@code type}, or the
     * class it is nested in, in this compilation.
     */
    private boolean isGeneratedByNonAbiProcessor(TypeElement type) {
      TypeElement topLevel = type;
      while (topLevel.getEnclosingElement() instanceof TypeElement) {
        topLevel = (TypeElement) topLevel.getEnclosingElement();
      }
      return typesFromNonAbiProcessors.contains(topLevel.getQualifiedName().toString());
    }

    /**
     * Records the on-demand import whose class source-only ABI generation takes for the simple name
     * at {@code head} instead of {@code type}, a top-level class of the file's own package. The
     * package shadows every on-demand import, so javac resolves the name to {@code type}; when the
     * reduced classpath lacks {@code type} but has a class of that name that an on-demand import
     * supplies (a package or type import, a static import, or the implicit import of {@code
     * java.lang}), source-only ABI generation resolves the name to that class, and the ABI names
     * the wrong class without an error. Source-only ABI generation also lacks {@code type} when
     * only an annotation processor that does not affect the ABI generates it. The implicit import
     * has no line of its own, so its record sits at the first such name in the file.
     */
    private void recordOnDemandImportShadowing(TreePath head, TypeElement type) {
      if (isAvailableToSourceOnlyAbi(type)) {
        return;
      }
      Name name = type.getSimpleName();
      TreePath location = null;
      TypeElement competitor = null;
      boolean implicit = false;
      for (TypeElement candidate : imports.getOnDemandTypes(name)) {
        if (candidate.equals(type) || !isAvailableToSourceOnlyAbi(candidate)) {
          continue;
        }
        TreePath importPath = imports.getOnDemandImportLocation(candidate);
        if (importPath == null) {
          if (location == null && competitor == null) {
            competitor = candidate;
            implicit = true;
          }
        } else if (location == null || isBefore(importPath, location)) {
          location = importPath;
          competitor = candidate;
          implicit = false;
        }
      }
      for (TypeElement container : imports.getOnDemandStaticTypeImportContainers(name)) {
        TreePath importPath = staticStarImports.get(container);
        if (importPath == null || (location != null && !isBefore(importPath, location))) {
          continue;
        }
        for (TypeElement member :
            Objects.requireNonNull(ElementFilter.typesIn(elements.getAllMembers(container)))) {
          if (member.getSimpleName().contentEquals(name)
              && member.getModifiers().contains(Modifier.STATIC)
              && imports.exposesMember(container, member)
              && isAvailableToSourceOnlyAbi(member)) {
            location = importPath;
            competitor = member;
            implicit = false;
            break;
          }
        }
      }
      if (competitor == null) {
        return;
      }
      TreePath recordPath = implicit ? head : Objects.requireNonNull(location);
      Shadowing shadowing =
          implicit
              ? implicitShadowings.computeIfAbsent(type, ignored -> new Shadowing(recordPath, true))
              : shadowings.computeIfAbsent(
                  recordPath.getLeaf(), ignored -> new Shadowing(recordPath, false));
      shadowing.competitors.put(
          type.getQualifiedName().toString(), competitor.getQualifiedName().toString());
      if (isGeneratedByNonAbiProcessor(type)) {
        shadowing.typesFromNonAbiProcessors.add(type.getQualifiedName().toString());
      }
    }

    private boolean isBefore(TreePath first, TreePath second) {
      return trees.getSourcePositions().getStartPosition(compilationUnit, first.getLeaf())
          < trees.getSourcePositions().getStartPosition(compilationUnit, second.getLeaf());
    }

    /**
     * Reports each on-demand import that {@link #recordStarImportSupplying} and {@link
     * #recordOnDemandImportShadowing} recorded.
     */
    void reportStarImports() {
      for (StarImport starImport : starImports.values()) {
        trees.printMessage(
            messageKind, starImportMessage(starImport), starImport.path.getLeaf(), compilationUnit);
      }
      for (Shadowing shadowing : shadowings.values()) {
        trees.printMessage(
            messageKind, shadowingMessage(shadowing), shadowing.path.getLeaf(), compilationUnit);
      }
      for (Shadowing shadowing : implicitShadowings.values()) {
        trees.printMessage(
            messageKind, shadowingMessage(shadowing), shadowing.path.getLeaf(), compilationUnit);
      }
    }

    /**
     * The error for classes of the file's own package that source-only ABI generation replaces with
     * classes an on-demand import supplies, because it lacks them. Tooling parses the last line,
     * which names the classes of the package: their providers are the edges.
     */
    private String shadowingMessage(Shadowing shadowing) {
      String simpleNames =
          shadowing.competitors.keySet().stream()
              .map(qualifiedName -> qualifiedName.substring(qualifiedName.lastIndexOf('.') + 1))
              .collect(Collectors.joining(", "));
      String packageTypes = String.join(", ", shadowing.competitors.keySet());
      String importedTypes = String.join(", ", shadowing.competitors.values());
      boolean plural = shadowing.competitors.size() > 1;
      Set<String> packageTypeSet = shadowing.competitors.keySet();
      String resolution =
          String.format(
              "Source-only ABI generation resolves %s %sto %s, but the compile resolves %s to %s"
                  + " of the file's own package, which %s.\n",
              simpleNames,
              shadowing.implicit ? "" : "through this on-demand import ",
              importedTypes,
              plural ? "them" : "it",
              packageTypes,
              unavailableReason(packageTypeSet, shadowing.typesFromNonAbiProcessors));
      String edge = providerEdge(packageTypeSet, shadowing.typesFromNonAbiProcessors);
      String fix;
      if (shadowing.implicit) {
        fix = String.format("Write %s as %s%s.\n", simpleNames, packageTypes, edge);
      } else {
        fix =
            String.format(
                "Import the names the file uses from this import explicitly (arc aast codemod"
                    + " --jast kosabiexpandjavastarimports %s -- --only-locations %s)%s.\n",
                ruleInfo.getRuleName(), codemodLocation(shadowing.path.getLeaf()), edge);
      }
      return resolution + fix + "KOSABI_JASABI_STAR_IMPORT: " + packageTypes;
    }

    /**
     * An on-demand import, or the implicit import of {@code java.lang}, and the classes of the
     * file's package that source-only ABI generation replaces with its classes.
     */
    private static final class Shadowing {
      private final TreePath path;
      private final boolean implicit;
      private final Map<String, String> competitors = new TreeMap<>();
      private final Set<String> typesFromNonAbiProcessors = new TreeSet<>();

      private Shadowing(TreePath path, boolean implicit) {
        this.path = path;
        this.implicit = implicit;
      }
    }

    /**
     * The error for an on-demand import that alone supplies types the file's ABI names, when
     * source-only ABI generation lacks their classes. Tooling parses the last line.
     */
    private String starImportMessage(StarImport starImport) {
      String simpleNames =
          starImport.types.stream()
              .map(name -> name.substring(name.lastIndexOf('.') + 1))
              .collect(Collectors.joining(", "));
      String qualifiedNames = String.join(", ", starImport.types);
      String packageName = enclosingPackage.getQualifiedName().toString();
      return String.format(
          "Source-only ABI generation resolves %s into package %s: this on-demand import alone"
              + " supplies the file's API with %s, and %s %s.\n"
              + "Import %s explicitly (arc aast codemod --jast kosabiexpandjavastarimports %s --"
              + " --only-locations %s)%s.\n"
              + "KOSABI_JASABI_STAR_IMPORT: %s",
          simpleNames,
          packageName.isEmpty() ? "(default)" : packageName,
          simpleNames,
          unavailableReason(starImport.types, starImport.typesFromNonAbiProcessors),
          qualifiedNames,
          simpleNames,
          ruleInfo.getRuleName(),
          codemodLocation(starImport.path.getLeaf()),
          providerEdge(starImport.types, starImport.typesFromNonAbiProcessors),
          qualifiedNames);
    }

    /**
     * Why source-only ABI generation lacks {@code types}, as the subject and verb of a clause
     * naming them.
     */
    private static String unavailableReason(Set<String> types, Set<String> generated) {
      if (generated.isEmpty()) {
        return "the reduced classpath lacks";
      }
      if (generated.equals(types)) {
        return "only an annotation processor that does not affect the ABI generates";
      }
      return "the reduced classpath lacks or only an annotation processor that does not affect the"
          + " ABI generates";
    }

    /**
     * The alternative fix for those of {@code types} that another target provides: a class an
     * annotation processor generates in this compilation has no provider to add.
     */
    private String providerEdge(Set<String> types, Set<String> generated) {
      String provided =
          types.stream()
              .filter(name -> !generated.contains(name))
              .collect(Collectors.joining(", "));
      if (provided.isEmpty()) {
        return "";
      }
      return String.format(
          ", or add the provider of %s to source_only_abi_deps in %s",
          provided, ruleInfo.getRuleName());
    }

    /**
     * The location the codemod's {@code --only-locations} takes for {@code tree}. javac keeps no
     * line map when line debug information is off ({@code -g:none}), so the line is then left for
     * the reader to fill in from the diagnostic.
     */
    private String codemodLocation(Tree tree) {
      LineMap lineMap = compilationUnit.getLineMap();
      if (lineMap == null) {
        return "<path of this file>:<line of this import>";
      }
      return "<path of this file>:"
          + lineMap.getLineNumber(
              trees.getSourcePositions().getStartPosition(compilationUnit, tree));
    }

    /** An on-demand import, and the types it alone supplies to the file's ABI. */
    private static final class StarImport {
      private final TreePath path;
      private final Set<String> types = new TreeSet<>();
      private final Set<String> typesFromNonAbiProcessors = new TreeSet<>();

      private StarImport(TreePath path) {
        this.path = path;
      }
    }

    /**
     * The error for a reference that names an inherited member type through supertypes missing from
     * the source-only ABI classpath. It lists the spellings that name the type without those
     * supertypes: through its declaring type, fully qualified, or imported. Only when none of them
     * can name it here does it ask for the providers of the missing supertypes. Tooling parses the
     * first sentence and the last line.
     */
    private String inheritedMemberTypeMessage(
        TypeElement memberType, TreePath path, Set<String> missingSupertypes) {
      String canonicalName = memberType.getQualifiedName().toString();
      StringBuilder message =
          new StringBuilder(
              String.format(
                  "Inherited member type %s requires missing supertypes during source-only ABI"
                      + " generation.\n",
                  canonicalName));
      List<TypeElement> chain = enclosingChain(memberType);
      String unnameable = whyNoSpellingNames(chain, path);
      if (unnameable == null) {
        String declaringSpelling =
            chain.stream()
                .map(type -> type.getSimpleName().toString())
                .collect(Collectors.joining("."));
        TypeElement top = chain.get(0);
        CompilationUnitTree unit = path.getCompilationUnit();
        List<String> spellings = new ArrayList<>();
        if (!simpleNameIsTaken(top, unit) && !isShadowed(top, path)) {
          spellings.add(
              simpleNameIsVisible(top, unit)
                  ? declaringSpelling
                  : String.format(
                      "%s (with import %s;)", declaringSpelling, top.getQualifiedName()));
        }
        spellings.add(canonicalName);
        message.append("Refer to it without those supertypes: write ");
        message.append(String.join(" or ", spellings));
        if (isImportable(chain, unit) && !isShadowed(memberType, path)) {
          message.append(
              String.format(
                  ", or add import %s; and write %s", canonicalName, memberType.getSimpleName()));
        }
        message.append(".\n");
        message.append(
            String.format(
                "To write %s automatically, run: arc aast codemod --jast"
                    + " qualifyinheritedmembertypes %s -- -member-types %s\n",
                spellings.get(0).equals(canonicalName) ? canonicalName : declaringSpelling,
                ruleInfo.getRuleName(),
                canonicalName));
      } else {
        message.append(
            String.format(
                "No spelling names it here without those supertypes: %s. Add the providers of the"
                    + " following classes to source_only_abi_deps in %s.\n",
                unnameable, ruleInfo.getRuleName()));
      }
      message.append("KOSABI_JASABI_MISSING_SUPERTYPES: ");
      message.append(missingSupertypes.stream().sorted().collect(Collectors.joining(", ")));
      return message.toString();
    }

    /** {@code memberType} and the types enclosing it, outermost first. */
    private static List<TypeElement> enclosingChain(TypeElement memberType) {
      List<TypeElement> chain = new ArrayList<>();
      for (Element type = memberType;
          type instanceof TypeElement;
          type = type.getEnclosingElement()) {
        chain.add((TypeElement) type);
      }
      Collections.reverse(chain);
      return chain;
    }

    /**
     * Why no spelling of the member type at {@code path} avoids the missing supertypes, or null if
     * the declaring-type, fully qualified and imported spellings do.
     */
    @Nullable
    private String whyNoSpellingNames(List<TypeElement> chain, TreePath path) {
      Scope scope = Objects.requireNonNull(trees.getScope(path));
      for (TypeElement type : chain) {
        if (!trees.isAccessible(scope, type)) {
          TypeElement from = scope.getEnclosingClass();
          return String.format(
              "%s is not accessible from %s",
              type.getQualifiedName(), from == null ? "this file" : from.getQualifiedName());
        }
      }
      TypeMirror referenced = trees.getTypeMirror(typePath(path));
      if (referenced instanceof DeclaredType) {
        for (TypeMirror enclosing = ((DeclaredType) referenced).getEnclosingType();
            enclosing instanceof DeclaredType;
            enclosing = ((DeclaredType) enclosing).getEnclosingType()) {
          if (!((DeclaredType) enclosing).getTypeArguments().isEmpty()) {
            return String.format(
                "it is an inner class of %s, and a qualified name would drop the type arguments",
                enclosing);
          }
        }
      }
      return null;
    }

    /** The path of the whole type at {@code path}, including its type arguments. */
    private static TreePath typePath(TreePath path) {
      TreePath parent = path.getParentPath();
      return parent != null && parent.getLeaf().getKind() == Tree.Kind.PARAMETERIZED_TYPE
          ? parent
          : path;
    }

    /**
     * Whether a single-type import of the member type compiles in {@code unit}: every type in
     * {@code chain} is accessible at the top level of the file, and no other type there has the
     * member type's simple name.
     */
    private boolean isImportable(List<TypeElement> chain, CompilationUnitTree unit) {
      Scope scope = Objects.requireNonNull(trees.getScope(new TreePath(unit)));
      for (TypeElement type : chain) {
        if (!trees.isAccessible(scope, type)) {
          return false;
        }
      }
      return !simpleNameIsTaken(chain.get(chain.size() - 1), unit);
    }

    /**
     * Whether a type parameter or a member type of a class enclosing {@code path} gives {@code
     * type}'s simple name to another type. That name then wins over an import, and over a top-level
     * type, when source-only ABI generation cannot see the inherited member type.
     */
    private boolean isShadowed(TypeElement type, TreePath path) {
      Name simpleName = type.getSimpleName();
      for (TreePath current = path; current != null; current = current.getParentPath()) {
        Tree leaf = current.getLeaf();
        if (leaf instanceof MethodTree
            && Objects.requireNonNull(((MethodTree) leaf).getTypeParameters()).stream()
                .anyMatch(
                    parameter ->
                        Objects.requireNonNull(parameter.getName()).contentEquals(simpleName))) {
          return true;
        }
        if (!(leaf instanceof ClassTree)) {
          continue;
        }
        if (Objects.requireNonNull(((ClassTree) leaf).getTypeParameters()).stream()
            .anyMatch(
                parameter ->
                    Objects.requireNonNull(parameter.getName()).contentEquals(simpleName))) {
          return true;
        }
        Element enclosing = trees.getElement(current);
        if (enclosing instanceof TypeElement) {
          for (TypeElement member :
              Objects.requireNonNull(
                  ElementFilter.typesIn(elements.getAllMembers((TypeElement) enclosing)))) {
            if (member.getSimpleName().contentEquals(simpleName) && !member.equals(type)) {
              return true;
            }
          }
        }
      }
      return false;
    }

    /**
     * Whether a single import or a top-level type of {@code unit} gives {@code type}'s simple name
     * to another type.
     */
    private static boolean simpleNameIsTaken(TypeElement type, CompilationUnitTree unit) {
      Name simpleName = type.getSimpleName();
      String qualifiedName = type.getQualifiedName().toString();
      for (ImportTree importTree : unit.getImports()) {
        Tree imported = importTree.getQualifiedIdentifier();
        if (imported instanceof MemberSelectTree
            && ((MemberSelectTree) imported).getIdentifier().contentEquals(simpleName)
            && !imported.toString().equals(qualifiedName)) {
          return true;
        }
      }
      String unitPackage = packageName(unit);
      for (Tree declaration : unit.getTypeDecls()) {
        if (declaration instanceof ClassTree) {
          Name declared = ((ClassTree) declaration).getSimpleName();
          String declaredName =
              unitPackage.isEmpty() ? declared.toString() : unitPackage + "." + declared;
          if (declared.contentEquals(simpleName) && !declaredName.equals(qualifiedName)) {
            return true;
          }
        }
      }
      return false;
    }

    /**
     * Whether the simple name of the top-level type {@code top} names it in {@code unit} without
     * another import: it is in the same package or {@code java.lang}, or imported already.
     */
    private static boolean simpleNameIsVisible(TypeElement top, CompilationUnitTree unit) {
      Element enclosing = top.getEnclosingElement();
      String topPackage =
          enclosing instanceof PackageElement
              ? ((PackageElement) enclosing).getQualifiedName().toString()
              : "";
      if (topPackage.equals(packageName(unit)) || topPackage.equals("java.lang")) {
        return true;
      }
      for (ImportTree importTree : unit.getImports()) {
        if (importTree.isStatic()) {
          continue;
        }
        String imported = importTree.getQualifiedIdentifier().toString();
        if (imported.contentEquals(top.getQualifiedName()) || imported.equals(topPackage + ".*")) {
          return true;
        }
      }
      return false;
    }

    private static String packageName(CompilationUnitTree unit) {
      return unit.getPackageName() == null ? "" : unit.getPackageName().toString();
    }

    /**
     * Whether code outside the top-level class can use the declaration of {@code element} against
     * an ABI. It can when no class enclosing {@code element} is private. Otherwise it reaches a
     * private member class's members only through a class accessible outside the top-level class
     * that inherits them, so the innermost class enclosing {@code element}, or a private class
     * enclosing that, has to be a supertype, directly or indirectly, of such a class. A private
     * class that only appears in accessible signatures does not count: code outside cannot use its
     * members against either ABI.
     */
    private boolean isReachableFromOutside(Element element) {
      List<TypeElement> enclosingTypes = new ArrayList<>();
      for (Element scope = element; scope != null; scope = scope.getEnclosingElement()) {
        if (scope instanceof TypeElement) {
          enclosingTypes.add((TypeElement) scope);
        }
      }
      if (enclosingTypes.stream().noneMatch(ValidatingListener::isPrivate)) {
        return true;
      }
      Set<TypeElement> exposed =
          exposedSupertypes.computeIfAbsent(
              enclosingTypes.get(enclosingTypes.size() - 1), ValidatingListener::exposedSupertypes);
      for (int i = 0; i < enclosingTypes.size(); i++) {
        TypeElement type = enclosingTypes.get(i);
        if ((i == 0 || isPrivate(type)) && exposed.contains(type)) {
          return true;
        }
      }
      return false;
    }

    /**
     * The supertypes, direct or indirect, of {@code topLevel} and of the classes nested in it that
     * code outside it can access.
     */
    private static Set<TypeElement> exposedSupertypes(TypeElement topLevel) {
      Set<TypeElement> supertypes = new HashSet<>();
      Deque<TypeElement> accessible = new ArrayDeque<>();
      accessible.add(topLevel);
      while (!accessible.isEmpty()) {
        TypeElement type = accessible.removeFirst();
        addSupertypes(type, supertypes);
        for (TypeElement member :
            Objects.requireNonNull(ElementFilter.typesIn(type.getEnclosedElements()))) {
          if (!isPrivate(member)) {
            accessible.add(member);
          }
        }
      }
      return supertypes;
    }

    private static boolean isPrivate(Element element) {
      return element.getModifiers().contains(Modifier.PRIVATE);
    }

    private static void addSupertypes(TypeElement type, Set<TypeElement> supertypes) {
      List<TypeMirror> direct = new ArrayList<>(type.getInterfaces());
      direct.add(type.getSuperclass());
      for (TypeMirror supertype : direct) {
        if (supertype instanceof DeclaredType) {
          Element supertypeElement = ((DeclaredType) supertype).asElement();
          if (supertypeElement instanceof TypeElement
              && supertypes.add((TypeElement) supertypeElement)) {
            addSupertypes((TypeElement) supertypeElement, supertypes);
          }
        }
      }
    }

    /**
     * Whether references from {@code element} are left out of both ABIs: it is, or is inside, a
     * private field, method or constructor, or a local or anonymous class. Private member types are
     * not left out; both ABIs keep them with their non-private members.
     */
    private static boolean isOutsideAbi(Element element) {
      for (Element scope = element; scope != null; scope = scope.getEnclosingElement()) {
        if (scope instanceof TypeElement) {
          NestingKind nestingKind = ((TypeElement) scope).getNestingKind();
          if (nestingKind == NestingKind.LOCAL || nestingKind == NestingKind.ANONYMOUS) {
            return true;
          }
        } else if (scope.getModifiers().contains(Modifier.PRIVATE)) {
          return true;
        }
      }
      return false;
    }

    private void collectMissingConstantProviders(
        VariableElement constant, Set<VariableElement> visited, Set<String> missingProviders) {
      if (!visited.add(constant)) {
        return;
      }
      TreePath declaration = trees.getPath(constant);
      if (declaration != null && declaration.getLeaf() instanceof VariableTree) {
        Tree initializer = ((VariableTree) declaration.getLeaf()).getInitializer();
        if (initializer != null) {
          new TreePathScanner<Void, Void>() {
            @Override
            public Void visitIdentifier(IdentifierTree node, Void unused) {
              inspectConstant();
              return null;
            }

            @Override
            public Void visitMemberSelect(MemberSelectTree node, Void unused) {
              inspectConstant();
              return null;
            }

            private void inspectConstant() {
              Element element = trees.getElement(getCurrentPath());
              if (element instanceof VariableElement
                  && ((VariableElement) element).getConstantValue() != null) {
                collectReferenceProviders(
                    getCurrentPath(), (VariableElement) element, missingProviders);
                collectMissingConstantProviders(
                    (VariableElement) element, visited, missingProviders);
              }
            }
          }.scan(new TreePath(declaration, initializer), null);
        }
        return;
      }
      TypeElement owner = (TypeElement) constant.getEnclosingElement();
      if (!fileManager.typeWillBeAvailable(owner)) {
        missingProviders.add(owner.getQualifiedName().toString());
      }
    }

    /**
     * Adds the classes that source-only ABI generation needs, and will not have, to resolve the
     * constant reference at {@code reference} as the full compilation did: the classes its
     * qualifier names, and those that {@code Resolve.findField} searches for the field, from the
     * qualifier or, for a simple name, from the enclosing classes and then the static import that
     * supplies it in the reference's own compilation unit. A simple name that none of them supplies
     * names the field's class.
     */
    private void collectReferenceProviders(
        TreePath reference, VariableElement constant, Set<String> missingProviders) {
      TypeElement declarer = (TypeElement) constant.getEnclosingElement();
      Tree leaf = reference.getLeaf();
      if (leaf instanceof MemberSelectTree) {
        TreePath qualifier = new TreePath(reference, ((MemberSelectTree) leaf).getExpression());
        Element qualifierElement = trees.getElement(qualifier);
        if (qualifierElement instanceof TypeElement) {
          collectTypeNameProviders(qualifier, missingProviders);
          collectSearchProviders((TypeElement) qualifierElement, declarer, false, missingProviders);
        }
        // An expression qualifier does not make a constant expression.
        return;
      }
      if (collectScopeProviders(reference, declarer, missingProviders)) {
        return;
      }
      UnitImports unitImports = importsOf(reference.getCompilationUnit());
      for (List<TreePath> containers :
          List.of(
              unitImports.namedStatic.getOrDefault(constant.getSimpleName(), List.of()),
              unitImports.onDemandStatic)) {
        boolean supplied = false;
        for (TreePath container : containers) {
          TypeElement type = (TypeElement) Objects.requireNonNull(trees.getElement(container));
          if (reaches(type, declarer, new HashSet<>())) {
            supplied = true;
            collectTypeNameProviders(container, missingProviders);
            // javac reads every supertype of a statically imported class.
            collectSearchProviders(type, declarer, true, missingProviders);
          }
        }
        if (supplied) {
          return;
        }
      }
      missingProviders.add(declarer.getQualifiedName().toString());
    }

    /** Adds the unavailable classes that javac reads to resolve the type named at {@code path}. */
    private void collectTypeNameProviders(TreePath path, Set<String> missingProviders) {
      TypeElement type = (TypeElement) Objects.requireNonNull(trees.getElement(path));
      Tree leaf = path.getLeaf();
      if (type.getNestingKind() == NestingKind.MEMBER) {
        TypeElement declarer = (TypeElement) Objects.requireNonNull(type.getEnclosingElement());
        if (leaf instanceof MemberSelectTree) {
          TreePath qualifier = new TreePath(path, ((MemberSelectTree) leaf).getExpression());
          Element qualifierElement = trees.getElement(qualifier);
          if (qualifierElement instanceof TypeElement) {
            collectTypeNameProviders(qualifier, missingProviders);
            collectSearchProviders(
                (TypeElement) qualifierElement, declarer, false, missingProviders);
            return;
          }
        } else {
          if (collectScopeProviders(path, declarer, missingProviders)) {
            return;
          }
          TreePath importLocation = importsOf(path.getCompilationUnit()).singleType.get(type);
          if (importLocation != null) {
            collectTypeNameProviders(importLocation, missingProviders);
            return;
          }
        }
        for (Element scope = declarer;
            scope instanceof TypeElement;
            scope = scope.getEnclosingElement()) {
          if (!fileManager.typeWillBeAvailable((TypeElement) scope)) {
            missingProviders.add(((TypeElement) scope).getQualifiedName().toString());
          }
        }
      }
      if (!fileManager.typeWillBeAvailable(type)) {
        missingProviders.add(type.getQualifiedName().toString());
      }
    }

    /**
     * Adds the classes needed to find a member of {@code declarer} by simple name at {@code path}:
     * javac searches the enclosing classes, innermost first, up to the first one that has the
     * member.
     *
     * @return whether an enclosing class has the member
     */
    private boolean collectScopeProviders(
        TreePath path, TypeElement declarer, Set<String> missingProviders) {
      for (TypeElement scope : memberScopes(path)) {
        if (reaches(scope, declarer, new HashSet<>())) {
          collectSearchProviders(scope, declarer, false, missingProviders);
          return true;
        }
        // Searched without success: only classes whose completion fails matter.
        searchReducedClasspath(
            scope, declarer, false, new HashSet<>(), missingProviders, new HashSet<>());
      }
      return false;
    }

    /**
     * Adds the classes needed to find a member of {@code declarer} from {@code start}, which has it
     * in the full compilation: the classes whose completion fails, and, when the member is out of
     * reach, the unavailable supertypes that lead to it.
     */
    private void collectSearchProviders(
        TypeElement start,
        TypeElement declarer,
        boolean searchPastDeclarer,
        Set<String> missingProviders) {
      Set<TypeElement> skipped = new LinkedHashSet<>();
      if (searchReducedClasspath(
          start, declarer, searchPastDeclarer, new HashSet<>(), missingProviders, skipped)) {
        return;
      }
      for (TypeElement type : skipped) {
        if (reaches(type, declarer, new HashSet<>())) {
          missingProviders.add(type.getQualifiedName().toString());
          searchReducedClasspath(
              type,
              declarer,
              searchPastDeclarer,
              new HashSet<>(),
              missingProviders,
              new HashSet<>());
        }
      }
    }

    /**
     * The imports of one compilation unit. A reference followed into another unit of this
     * compilation, such as the initializer of a constant declared there, resolves against that
     * unit's imports.
     */
    private static final class UnitImports {
      private final Map<Name, List<TreePath>> namedStatic = new HashMap<>();
      private final List<TreePath> onDemandStatic = new ArrayList<>();
      private final Map<Element, TreePath> singleType = new HashMap<>();
    }

    private UnitImports importsOf(CompilationUnitTree unit) {
      return importsByUnit.computeIfAbsent(unit, this::readImports);
    }

    private UnitImports readImports(CompilationUnitTree unit) {
      UnitImports result = new UnitImports();
      TreePath unitPath = new TreePath(unit);
      for (ImportTree importTree : unit.getImports()) {
        if (!(importTree.getQualifiedIdentifier() instanceof MemberSelectTree)) {
          continue;
        }
        MemberSelectTree imported = (MemberSelectTree) importTree.getQualifiedIdentifier();
        TreePath importedPath = new TreePath(new TreePath(unitPath, importTree), imported);
        boolean onDemand = imported.getIdentifier().contentEquals("*");
        if (!importTree.isStatic()) {
          if (!onDemand) {
            Element type = trees.getElement(importedPath);
            if (type instanceof TypeElement) {
              result.singleType.put(type, importedPath);
            }
          }
          continue;
        }
        TreePath container = new TreePath(importedPath, imported.getExpression());
        if (!(trees.getElement(container) instanceof TypeElement)) {
          continue;
        }
        if (onDemand) {
          result.onDemandStatic.add(container);
        } else {
          result
              .namedStatic
              .computeIfAbsent(imported.getIdentifier(), ignored -> new ArrayList<>())
              .add(container);
        }
      }
      return result;
    }

    /**
     * The classes whose members javac searches for a simple name at {@code path}, innermost first.
     * A class header sees the members of the enclosing classes only.
     */
    private List<TypeElement> memberScopes(TreePath path) {
      List<TypeElement> scopes = new ArrayList<>();
      Tree child = path.getLeaf();
      for (TreePath parent = path.getParentPath();
          parent != null;
          parent = parent.getParentPath()) {
        Tree leaf = parent.getLeaf();
        if (leaf instanceof ClassTree && ((ClassTree) leaf).getMembers().contains(child)) {
          scopes.add((TypeElement) Objects.requireNonNull(trees.getElement(parent)));
        }
        child = leaf;
      }
      return scopes;
    }

    /**
     * Whether {@code Resolve.findField} or {@code findMemberType} reaches {@code declarer} from
     * {@code type} in the full compilation.
     */
    private boolean reaches(TypeElement type, TypeElement declarer, Set<TypeElement> visited) {
      if (type.equals(declarer)) {
        return true;
      }
      if (!visited.add(type)) {
        return false;
      }
      for (TypeMirror supertype : directSupertypes(type)) {
        if (supertype.getKind() == TypeKind.DECLARED
            && reaches((TypeElement) ((DeclaredType) supertype).asElement(), declarer, visited)) {
          return true;
        }
      }
      return false;
    }

    /**
     * Searches like {@code Resolve.findField} or {@code findMemberType} does in source-only ABI
     * generation: from {@code type}, its superclass and every interface, recursively, except the
     * supertypes of {@code declarer} unless {@code searchPastDeclarer}. A class compiled in this
     * run sees an unavailable supertype as an error type, which javac skips: it goes to {@code
     * skipped}. javac fails to complete an unavailable supertype of any other class: it goes to
     * {@code missingProviders}, as does an unresolved supertype.
     *
     * @return whether {@code declarer} is reached
     */
    private boolean searchReducedClasspath(
        TypeElement type,
        TypeElement declarer,
        boolean searchPastDeclarer,
        Set<TypeElement> visited,
        Set<String> missingProviders,
        Set<TypeElement> skipped) {
      if (!visited.add(type)) {
        return false;
      }
      boolean found = type.equals(declarer);
      if (found && !searchPastDeclarer) {
        return true;
      }
      boolean compiledInCurrentRun = fileManager.isCompiledInCurrentRun(type);
      for (TypeMirror supertype : directSupertypes(type)) {
        if (supertype.getKind() != TypeKind.DECLARED) {
          if (supertype.getKind() != TypeKind.NONE) {
            missingProviders.add(supertype.toString());
          }
          continue;
        }
        TypeElement element = (TypeElement) ((DeclaredType) supertype).asElement();
        if (!fileManager.typeWillBeAvailable(element)) {
          if (compiledInCurrentRun) {
            skipped.add(element);
            continue;
          }
          missingProviders.add(element.getQualifiedName().toString());
        }
        found |=
            searchReducedClasspath(
                element, declarer, searchPastDeclarer, visited, missingProviders, skipped);
      }
      return found;
    }

    private static List<TypeMirror> directSupertypes(TypeElement type) {
      List<TypeMirror> supertypes = new ArrayList<>();
      supertypes.add(type.getSuperclass());
      supertypes.addAll(type.getInterfaces());
      return supertypes;
    }

    @Override
    public void onConstantReferenceFound(
        VariableElement constant, TreePath path, Element referencingElement) {
      if (reducedClasspathChecksOnly) {
        if (constant.getConstantValue() == null
            || isInDiscardedSourceAnnotation(path)
            || isOutsideAbi(referencingElement)) {
          return;
        }
        Set<String> missingProviders = new TreeSet<>();
        collectReferenceProviders(path, constant, missingProviders);
        collectMissingConstantProviders(constant, new HashSet<>(), missingProviders);
        if (!missingProviders.isEmpty()) {
          trees.printMessage(
              messageKind,
              String.format(
                  "This constant requires unavailable providers during source-only ABI"
                      + " generation.\n"
                      + "Add the providers of the following classes to source_only_abi_deps in"
                      + " %s.\n"
                      + "SOURCE_ONLY_ABI_MISSING_CONSTANT_PROVIDERS: %s",
                  ruleInfo.getRuleName(), String.join(", ", missingProviders)),
              path.getLeaf(),
              path.getCompilationUnit());
        }
        return;
      }
      TypeElement constantEnclosingType = (TypeElement) constant.getEnclosingElement();

      if (fileManager.typeWillBeAvailable(constantEnclosingType)) {
        // All good!
        return;
      }

      String owningTarget = fileManager.getOwningTarget(constant);
      trees.printMessage(
          messageKind,
          String.format(
              "This constant will not be available during source-only ABI generation.\n"
                  + "To fix, add %s to this target's source_only_abi_deps.\n"
                  + "A better fix is to move %s to a new rule that contains only\n"
                  + "constants, and add that rule to this target's source_only_abi_deps.\n",
              owningTarget, constant.getEnclosingElement().getSimpleName()),
          path.getLeaf(),
          path.getCompilationUnit());
    }
  }
}
