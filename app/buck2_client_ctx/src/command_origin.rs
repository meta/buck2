/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_cli_proto::CommandOrigin;

/// Whether this command runs on a person's behalf, and what decided it. An agent acting with a
/// person's identity counts as that person: this does not tell a human from an agent.
///
/// A process certificate carries a set of identities, read as a whole. Their types are the ACL
/// identity types of `configerator/structs/infrasec/if/acl.thrift`:
/// - `USER` names a person, also when an agent acts for that person
///   ([wiki](https://wiki.internalmeta.com/wiki/XSF/IAM_for_Agents/Agent_Identity_Attributes_-_Overview)).
/// - `CREWMATE` names a non-human worker with an identity of its own
///   ([wiki](https://wiki.internalmeta.com/wiki/XSF/Identity_%26_Access/Crewmates)).
/// - `SANDBOX` names the owner of the development environment a process runs in, for a process
///   that does not hold the owner's `USER` identity
///   ([note](https://fb.workplace.com/notes/1212034326395505)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OnBehalfOf {
    #[cfg(fbcode_build)]
    User(UserReason),
    /// The process certificate has a `CREWMATE` identity and no `USER` identity. Nothing in it
    /// says whether a person drives the Crewmate.
    #[cfg(fbcode_build)]
    Crewmate,
    NonUser(NonUserReason),
}

#[cfg(fbcode_build)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UserReason {
    Corp,
    /// The process certificate has a `USER` identity.
    UserCertificate,
    /// The process certificate has a `SANDBOX` identity that names a person, and no `USER` or
    /// `CREWMATE` identity: the command runs in that person's development environment. This
    /// says a person's environment ran the command, not which person: the identity names an
    /// owner of the environment, and whoever runs a command with it is reported as that owner.
    SandboxCertificate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NonUserReason {
    #[cfg(fbcode_build)]
    Ci,
    /// On a corp host, an account no person logs in as.
    #[cfg(fbcode_build)]
    NonHumanAccount,
    /// An engineering lab network, separate from corp and prod. See the
    /// [wiki](https://wiki.internalmeta.com/wiki/Labs%40Meta).
    #[cfg(fbcode_build)]
    Lab,
    /// The process certificate, possibly the host's, has identities, and none names a person or
    /// a Crewmate.
    #[cfg(fbcode_build)]
    NoUserIdentity,
    /// No identities could be read from the process certificate: it is missing, unreadable or
    /// corrupt. Every certificate carries at least one.
    #[cfg(fbcode_build)]
    CertificateUnreadable,
    #[cfg(all(fbcode_build, not(target_os = "linux")))]
    NotLinux,
    #[cfg(not(fbcode_build))]
    OpenSource,
}

/// The origin of the command this process runs. Failing to determine it does not fail the command:
/// the origin is then unknown, which is not a person's.
pub(crate) fn command_origin_of_this_process() -> buck2_error::Result<CommandOrigin> {
    origin_or_unknown(OnBehalfOf::of_this_process())
}

fn origin_or_unknown(
    on_behalf_of: buck2_error::Result<OnBehalfOf>,
) -> buck2_error::Result<CommandOrigin> {
    Ok(match on_behalf_of {
        Ok(on_behalf_of) => on_behalf_of.into(),
        Err(e) => {
            buck2_core::soft_error!("command_origin_undetermined", e);
            CommandOrigin::Unknown
        }
    })
}

impl OnBehalfOf {
    /// From whether this process runs in CI, and its network, account and certificate.
    fn of_this_process() -> buck2_error::Result<Self> {
        #[cfg(fbcode_build)]
        {
            if buck2_core::ci::is_ci()? {
                return Ok(OnBehalfOf::NonUser(NonUserReason::Ci));
            }
            Self::from_network(
                hostcaps::get_env(),
                Self::invoked_by_human,
                Self::from_process_certificate,
            )
        }
        #[cfg(not(fbcode_build))]
        Ok(OnBehalfOf::NonUser(NonUserReason::OpenSource))
    }

    /// Corp devices are people's devices; lab hosts are machines.
    #[cfg(fbcode_build)]
    fn from_network(
        environment: hostcaps::Env,
        invoked_by_human: impl FnOnce() -> bool,
        from_certificate: impl FnOnce() -> buck2_error::Result<Self>,
    ) -> buck2_error::Result<Self> {
        match environment {
            hostcaps::Env::Corp => Ok(if invoked_by_human() {
                OnBehalfOf::User(UserReason::Corp)
            } else {
                OnBehalfOf::NonUser(NonUserReason::NonHumanAccount)
            }),
            hostcaps::Env::Lab => Ok(OnBehalfOf::NonUser(NonUserReason::Lab)),
            hostcaps::Env::Prod | hostcaps::Env::Cloud => from_certificate(),
        }
    }

    /// `sudo` counts as the person who ran it.
    #[cfg(fbcode_build)]
    fn invoked_by_human() -> bool {
        user::current_username().is_ok_and(|name| user::is_human_unixname(&name))
    }

    /// Only a read that fails is a soft error. A missing or corrupt certificate reads as no
    /// identities, which is the state of the host and not a fault.
    #[cfg(all(fbcode_build, target_os = "linux"))]
    fn from_process_certificate() -> buck2_error::Result<Self> {
        Ok(match identity_env::try_system_identities_from_env() {
            Ok(identities) => Self::from_identities(identities.iter().map(|identity| {
                let identity = identity.as_ref();
                (identity.get_type(), identity.get_data())
            })),
            Err(e) => {
                buck2_core::soft_error!(
                    "command_origin_certificate_identities",
                    buck2_error::buck2_error!(
                        buck2_error::ErrorTag::Certs,
                        "Reading identities from the process certificate failed: {}",
                        e
                    )
                );
                OnBehalfOf::NonUser(NonUserReason::CertificateUnreadable)
            }
        })
    }

    /// From `(type, data)` identities. A `USER` identity decides before a `CREWMATE` one, and a
    /// `CREWMATE` one before a `SANDBOX` one. No identities at all is a certificate that could
    /// not be read.
    #[cfg(all(fbcode_build, any(target_os = "linux", test)))]
    fn from_identities<'a>(identities: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let mut any = false;
        let mut crewmate = false;
        let mut sandbox_of_a_person = false;
        for (identity_type, data) in identities {
            any = true;
            match identity_type {
                "USER" => return OnBehalfOf::User(UserReason::UserCertificate),
                "CREWMATE" => crewmate = true,
                "SANDBOX" => sandbox_of_a_person |= Self::names_a_person(data),
                _ => {}
            }
        }
        if crewmate {
            OnBehalfOf::Crewmate
        } else if sandbox_of_a_person {
            OnBehalfOf::User(UserReason::SandboxCertificate)
        } else if any {
            OnBehalfOf::NonUser(NonUserReason::NoUserIdentity)
        } else {
            OnBehalfOf::NonUser(NonUserReason::CertificateUnreadable)
        }
    }

    /// A development environment nobody has reserved is owned by a placeholder or service
    /// account.
    #[cfg(all(fbcode_build, any(target_os = "linux", test)))]
    fn names_a_person(unixname: &str) -> bool {
        user::is_human_unixname(unixname) && !user::is_devserver_placeholder_unixname(unixname)
    }

    /// Production hosts that are not Linux are CI and build machines.
    #[cfg(all(fbcode_build, not(target_os = "linux")))]
    fn from_process_certificate() -> buck2_error::Result<Self> {
        Ok(OnBehalfOf::NonUser(NonUserReason::NotLinux))
    }
}

impl From<OnBehalfOf> for CommandOrigin {
    fn from(on_behalf_of: OnBehalfOf) -> Self {
        match on_behalf_of {
            #[cfg(fbcode_build)]
            OnBehalfOf::User(UserReason::Corp) => CommandOrigin::UserCorp,
            #[cfg(fbcode_build)]
            OnBehalfOf::User(UserReason::UserCertificate) => CommandOrigin::UserCertificate,
            #[cfg(fbcode_build)]
            OnBehalfOf::User(UserReason::SandboxCertificate) => {
                CommandOrigin::UserSandboxCertificate
            }
            #[cfg(fbcode_build)]
            OnBehalfOf::Crewmate => CommandOrigin::CrewmateCertificate,
            #[cfg(fbcode_build)]
            OnBehalfOf::NonUser(NonUserReason::Ci) => CommandOrigin::NonUserCi,
            #[cfg(fbcode_build)]
            OnBehalfOf::NonUser(NonUserReason::NonHumanAccount) => {
                CommandOrigin::NonUserNonHumanAccount
            }
            #[cfg(fbcode_build)]
            OnBehalfOf::NonUser(NonUserReason::Lab) => CommandOrigin::NonUserLab,
            #[cfg(fbcode_build)]
            OnBehalfOf::NonUser(NonUserReason::NoUserIdentity) => {
                CommandOrigin::NonUserNoUserIdentity
            }
            #[cfg(fbcode_build)]
            OnBehalfOf::NonUser(NonUserReason::CertificateUnreadable) => {
                CommandOrigin::NonUserCertificateUnreadable
            }
            #[cfg(all(fbcode_build, not(target_os = "linux")))]
            OnBehalfOf::NonUser(NonUserReason::NotLinux) => CommandOrigin::NonUserNotLinux,
            #[cfg(not(fbcode_build))]
            OnBehalfOf::NonUser(NonUserReason::OpenSource) => CommandOrigin::NonUserOpenSource,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(not(fbcode_build))]
    fn open_source_commands_are_not_on_behalf_of_a_user() {
        let on_behalf_of = OnBehalfOf::of_this_process().unwrap();
        assert_eq!(
            CommandOrigin::from(on_behalf_of),
            CommandOrigin::NonUserOpenSource
        );
    }

    #[test]
    fn an_undetermined_origin_is_unknown_and_not_a_persons() {
        let failed = Err(buck2_error::buck2_error!(
            buck2_error::ErrorTag::Environment,
            "Cannot tell"
        ));
        let origin = origin_or_unknown(failed).unwrap();
        assert_eq!(origin, CommandOrigin::Unknown);
        assert!(!origin.is_user());
    }

    #[test]
    #[cfg(fbcode_build)]
    fn certificate_identities_decide() {
        assert_eq!(
            OnBehalfOf::from_identities([
                ("MACHINE", "devvm1.abc0.facebook.com"),
                ("USER", "alice"),
                ("MACHINE_TIER", "devvm"),
            ]),
            OnBehalfOf::User(UserReason::UserCertificate)
        );
        assert_eq!(
            OnBehalfOf::from_identities([("CREWMATE", "123"), ("MACHINE", "twshared1.abc0")]),
            OnBehalfOf::Crewmate
        );
        assert_eq!(
            OnBehalfOf::from_identities([("CREWMATE", "123"), ("USER", "alice")]),
            OnBehalfOf::User(UserReason::UserCertificate),
            "a person's identity decides before a Crewmate's"
        );
        assert_eq!(
            OnBehalfOf::from_identities([
                ("SERVICE_IDENTITY", "some_service"),
                ("MACHINE", "twshared1.abc0"),
            ]),
            OnBehalfOf::NonUser(NonUserReason::NoUserIdentity)
        );
        assert_eq!(
            OnBehalfOf::from_identities([]),
            OnBehalfOf::NonUser(NonUserReason::CertificateUnreadable),
            "no identities is a certificate that could not be read, not automation's certificate"
        );
        assert!(
            !CommandOrigin::from(OnBehalfOf::Crewmate).is_user(),
            "a Crewmate is reported, and does not count as a person"
        );
    }

    #[test]
    #[cfg(fbcode_build)]
    fn a_sandbox_identity_counts_as_its_owner() {
        let sandbox_of_alice = OnBehalfOf::from_identities([
            ("SANDBOX", "alice"),
            ("SERVICE_IDENTITY", "nest_sandbox"),
        ]);
        assert_eq!(
            sandbox_of_alice,
            OnBehalfOf::User(UserReason::SandboxCertificate)
        );
        assert!(CommandOrigin::from(sandbox_of_alice).is_user());
        assert_eq!(
            OnBehalfOf::from_identities([("SANDBOX", "alice"), ("USER", "alice")]),
            OnBehalfOf::User(UserReason::UserCertificate),
            "a person's own identity decides before their sandbox's"
        );
        assert_eq!(
            OnBehalfOf::from_identities([("SANDBOX", "alice"), ("CREWMATE", "123")]),
            OnBehalfOf::Crewmate,
            "a Crewmate in a person's sandbox is still a Crewmate"
        );
        for owner in ["devenvuser2556", "svcscm", "svc-some_service"] {
            assert_eq!(
                OnBehalfOf::from_identities([
                    ("SANDBOX", owner),
                    ("SERVICE_IDENTITY", "www_sandbox"),
                ]),
                OnBehalfOf::NonUser(NonUserReason::NoUserIdentity),
                "`{owner}` is not a person"
            );
        }
        assert_eq!(
            OnBehalfOf::from_identities([("SANDBOX", "devenvuser2556"), ("SANDBOX", "alice")]),
            OnBehalfOf::User(UserReason::SandboxCertificate),
            "one owner who is a person is enough"
        );
    }

    #[test]
    #[cfg(fbcode_build)]
    fn environment_decides_before_the_certificate() {
        let unreachable_human = || -> bool { panic!("the account only matters on corp") };
        let unreachable = || -> buck2_error::Result<OnBehalfOf> {
            panic!("the certificate is not consulted on corp or lab")
        };
        assert_eq!(
            OnBehalfOf::from_network(hostcaps::Env::Corp, || true, unreachable).unwrap(),
            OnBehalfOf::User(UserReason::Corp),
            "corp devices are people's devices"
        );
        assert_eq!(
            OnBehalfOf::from_network(hostcaps::Env::Corp, || false, unreachable).unwrap(),
            OnBehalfOf::NonUser(NonUserReason::NonHumanAccount),
            "unless no person logs in as the account"
        );
        assert_eq!(
            OnBehalfOf::from_network(hostcaps::Env::Lab, unreachable_human, unreachable).unwrap(),
            OnBehalfOf::NonUser(NonUserReason::Lab)
        );
        let from_certificate = OnBehalfOf::NonUser(NonUserReason::CertificateUnreadable);
        assert_eq!(
            OnBehalfOf::from_network(hostcaps::Env::Prod, unreachable_human, || Ok(
                from_certificate
            ))
            .unwrap(),
            from_certificate,
            "prod follows the certificate"
        );
        assert_eq!(
            OnBehalfOf::from_network(hostcaps::Env::Cloud, unreachable_human, || Ok(
                from_certificate
            ))
            .unwrap(),
            from_certificate,
            "cloud follows the certificate"
        );
    }
}
