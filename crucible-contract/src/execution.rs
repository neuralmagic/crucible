use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Execution {
    Container {
        image: ContainerImage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_dir: Option<WorkingDirectory>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resources: Option<ResourceRequirements>,
    },
    Process {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_dir: Option<WorkingDirectory>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resources: Option<ResourceRequirements>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(try_from = "String", into = "String")]
pub struct ContainerImage(String);

impl ContainerImage {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn registry_reference(&self) -> Result<String, ImageError> {
        self.0
            .parse::<oci_spec::distribution::Reference>()
            .map(|reference| reference.whole())
            .map_err(ImageError::InvalidImage)
    }
}

impl TryFrom<String> for ContainerImage {
    type Error = ImageError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() > 1024 {
            return Err(ImageError::ImageTooLong { bytes: value.len() });
        }
        value
            .parse::<oci_spec::distribution::Reference>()
            .map_err(ImageError::InvalidImage)?;
        Ok(Self(value))
    }
}

impl From<ContainerImage> for String {
    fn from(image: ContainerImage) -> Self {
        image.0
    }
}

impl fmt::Display for ContainerImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    #[error("execution.image has {bytes} bytes; at most 1024 are accepted")]
    ImageTooLong { bytes: usize },
    #[error(
        "execution.image is not an OCI image reference: {0}; use a repository with an optional tag or digest, without a URL scheme or credentials"
    )]
    InvalidImage(oci_spec::distribution::ParseError),
}

impl Execution {
    pub fn resources(&self) -> Option<&ResourceRequirements> {
        match self {
            Self::Container { resources, .. } | Self::Process { resources, .. } => {
                resources.as_ref()
            }
        }
    }

    pub fn working_dir(&self) -> Option<&WorkingDirectory> {
        match self {
            Self::Container { working_dir, .. } | Self::Process { working_dir, .. } => {
                working_dir.as_ref()
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(try_from = "String", into = "String")]
pub struct WorkingDirectory(String);

#[derive(Debug, thiserror::Error)]
#[error(
    "execution.working_dir must be a nonempty workspace-relative path of at most 4096 bytes, without parent traversal, backslashes, colons, or control characters"
)]
pub struct WorkingDirectoryError;

impl TryFrom<String> for WorkingDirectory {
    type Error = WorkingDirectoryError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty()
            || value.len() > 4096
            || value.starts_with('/')
            || value.contains('\\')
            || value.contains(':')
            || value.chars().any(char::is_control)
            || value.split('/').any(|part| part == "..")
        {
            return Err(WorkingDirectoryError);
        }
        Ok(Self(value))
    }
}

impl WorkingDirectory {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<WorkingDirectory> for String {
    fn from(value: WorkingDirectory) -> Self {
        value.0
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ResourceAmounts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<u32>, minimum = 1))]
    pub cpu_millis: Option<std::num::NonZeroU32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<u32>, minimum = 1))]
    pub memory_mib: Option<std::num::NonZeroU32>,
}

impl ResourceAmounts {
    fn is_empty(&self) -> bool {
        self.cpu_millis.is_none() && self.memory_mib.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(try_from = "ResourceRequirementsWire")]
pub struct ResourceRequirements {
    #[serde(skip_serializing_if = "ResourceAmounts::is_empty")]
    requests: ResourceAmounts,
    #[serde(skip_serializing_if = "ResourceAmounts::is_empty")]
    limits: ResourceAmounts,
}

impl ResourceRequirements {
    pub fn requests(&self) -> &ResourceAmounts {
        &self.requests
    }
    pub fn limits(&self) -> &ResourceAmounts {
        &self.limits
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResourceRequirementsWire {
    #[serde(default)]
    requests: ResourceAmounts,
    #[serde(default)]
    limits: ResourceAmounts,
}

#[derive(Debug, thiserror::Error)]
pub enum ResourceError {
    #[error("execution.resources must declare at least one CPU or memory request or limit")]
    Empty,
    #[error(
        "execution.resources.requests.{resource} is {request}, exceeding limits.{resource} = {limit}"
    )]
    RequestExceedsLimit {
        resource: &'static str,
        request: u32,
        limit: u32,
    },
}

impl TryFrom<ResourceRequirementsWire> for ResourceRequirements {
    type Error = ResourceError;

    fn try_from(value: ResourceRequirementsWire) -> Result<Self, Self::Error> {
        if value.requests.is_empty() && value.limits.is_empty() {
            return Err(ResourceError::Empty);
        }
        for (resource, request, limit) in [
            (
                "cpu_millis",
                value.requests.cpu_millis.map(|n| n.get()),
                value.limits.cpu_millis.map(|n| n.get()),
            ),
            (
                "memory_mib",
                value.requests.memory_mib.map(|n| n.get()),
                value.limits.memory_mib.map(|n| n.get()),
            ),
        ] {
            if let (Some(request), Some(limit)) = (request, limit)
                && request > limit
            {
                return Err(ResourceError::RequestExceedsLimit {
                    resource,
                    request,
                    limit,
                });
            }
        }
        Ok(Self {
            requests: value.requests,
            limits: value.limits,
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::execution::ContainerImage;

    #[test]
    fn image_references_retain_tags_ports_and_digests() {
        for image in [
            "alpine:3.21".to_owned(),
            "registry.example:5000/team/tool:v2".to_owned(),
            format!("registry.example/team/tool@sha256:{}", "a".repeat(64)),
        ] {
            let parsed: ContainerImage = serde_json::from_value(image.clone().into()).unwrap();
            assert_eq!(parsed.as_str(), image);
            assert_eq!(serde_json::to_value(parsed).unwrap(), image);
        }
    }

    #[test]
    fn transport_named_repositories_are_qualified_as_registry_images() {
        for name in [
            "docker-archive",
            "oci-archive",
            "oci",
            "dir",
            "docker-daemon",
            "containers-storage",
            "sif",
            "docker",
        ] {
            let image = ContainerImage::try_from(format!("{name}:payload.tar")).unwrap();
            assert_eq!(
                image.registry_reference().unwrap(),
                format!("docker.io/library/{name}:payload.tar")
            );
        }
    }

    #[test]
    fn invalid_images_are_refused_without_repeating_possible_credentials() {
        for image in [
            "",
            "bad image",
            "https://secret:password@example.com/tool",
            "x@sha256:bad",
        ] {
            let error = ContainerImage::try_from(image.to_owned())
                .unwrap_err()
                .to_string();
            assert!(error.contains("execution.image"));
            assert!(!error.contains("password"));
        }
        assert!(ContainerImage::try_from("x".repeat(1025)).is_err());
    }
    #[test]
    fn execution_requirements_preserve_requests_limits_and_working_directory() {
        for kind in ["container", "process"] {
            let mut value = serde_json::json!({"kind":kind, "working_dir":"packages/app", "resources":{
                "requests":{"cpu_millis":250,"memory_mib":256},
                "limits":{"cpu_millis":1000,"memory_mib":2048}
            }});
            if kind == "container" {
                value["image"] = "alpine:3.21".into();
            }
            let execution: crate::execution::Execution =
                serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(execution).unwrap(), value);
        }
    }

    #[test]
    fn execution_requirements_refuse_invalid_bounds_and_directory_paths() {
        for directory in [
            "",
            "/tmp",
            "../app",
            "app/../../other",
            "C:/app",
            "app\\other",
            "app\nother",
        ] {
            assert!(
                crate::execution::WorkingDirectory::try_from(directory.to_owned()).is_err(),
                "{directory:?}"
            );
        }
        for resources in [
            serde_json::json!({}),
            serde_json::json!({"limits":{"cpu_millis":0}}),
            serde_json::json!({"limits":{"memory_mib":-1}}),
            serde_json::json!({"limits":{"cpu_millis":0.5}}),
            serde_json::json!({"limits":{"memory_mib":4294967296_u64}}),
            serde_json::json!({"requests":{"cpu_millis":2000},"limits":{"cpu_millis":1000}}),
            serde_json::json!({"requests":{"memory_mib":2048},"limits":{"memory_mib":1024}}),
            serde_json::json!({"limits":{"memory":512}}),
        ] {
            assert!(
                serde_json::from_value::<crate::execution::ResourceRequirements>(resources.clone())
                    .is_err(),
                "{resources}"
            );
        }
        assert!(
            serde_json::from_value::<crate::execution::Execution>(
                serde_json::json!({"kind":"process","image":"alpine"})
            )
            .is_err()
        );
    }
}
