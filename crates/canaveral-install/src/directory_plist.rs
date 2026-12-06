use crate::{Error, Result};
use roxmltree::{Document, Node, ParsingOptions};
use serde_json::{Map, Value};

pub(crate) fn parse(bytes: &[u8]) -> Result<Value> {
    let invalid = || Error::Invalid("unexpected Directory Services plist");
    let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
    let document = Document::parse_with_options(
        text,
        ParsingOptions {
            // Apple plists declare an external DTD. There is no entity resolver.
            allow_dtd: true,
            nodes_limit: 16_384,
            ..ParsingOptions::default()
        },
    )
    .map_err(|_| invalid())?;
    let root = document.root_element();
    let mut children = elements(root)?;
    let dict = children.next().ok_or_else(invalid)?;
    if !root.has_tag_name("plist") || !dict.has_tag_name("dict") || children.next().is_some() {
        return Err(invalid());
    }

    let mut record = Map::new();
    let mut entries = elements(dict)?;
    while let Some(key) = entries.next() {
        if !key.has_tag_name("key") {
            return Err(invalid());
        }
        let key = text_value(key).ok_or_else(invalid)?;
        let value = entries.next().ok_or_else(invalid)?;
        // Ownership checks consume arrays of strings. Keep unsupported values
        // present as null so an opaque authentication attribute cannot look absent.
        let value = if value.has_tag_name("array") {
            Value::Array(
                elements(value)?
                    .map(|child| {
                        if child.has_tag_name("string") {
                            text_value(child).map_or(Value::Null, Value::String)
                        } else {
                            Value::Null
                        }
                    })
                    .collect(),
            )
        } else {
            Value::Null
        };
        if record.insert(key, value).is_some() {
            return Err(invalid());
        }
    }
    Ok(Value::Object(record))
}

fn elements<'a, 'input>(node: Node<'a, 'input>) -> Result<impl Iterator<Item = Node<'a, 'input>>> {
    if node
        .children()
        .filter(Node::is_text)
        .any(|child| child.text().is_some_and(|text| !text.trim().is_empty()))
    {
        return Err(Error::Invalid(
            "unexpected text in the Directory Services plist",
        ));
    }
    Ok(node.children().filter(Node::is_element))
}

fn text_value(node: Node<'_, '_>) -> Option<String> {
    if node.children().any(|child| child.is_element()) {
        return None;
    }
    Some(
        node.children()
            .filter(Node::is_text)
            .filter_map(|child| child.text())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn captured_directory_services_xml_preserves_arrays_and_opaque_values() {
        let captured = include_str!("../fixtures/dscl-user.plist");
        let opaque_auth = captured.replace(
            "dsAttrTypeNative:accountPolicyData",
            "dsAttrTypeStandard:AuthenticationAuthority",
        );
        for xml in [captured, opaque_auth.as_str()] {
            let record = parse(xml.as_bytes()).unwrap();
            assert_eq!(
                record["dsAttrTypeStandard:RealName"],
                json!(["Canaveral Core 1e1394fc-1558-478a-939c-457a9c5e0cb9"])
            );
            assert_eq!(
                record["dsAttrTypeStandard:GeneratedUID"],
                json!(["1E1394FC-1558-478A-939C-457A9C5E0CB9"])
            );
            assert_eq!(
                record["dsAttrTypeNative:recordtype"],
                json!(["dsRecTypeStandard:Users", "dsRecTypeNative:users"])
            );
        }
        let record = parse(captured.as_bytes()).unwrap();
        assert_eq!(record["dsAttrTypeNative:accountPolicyData"], json!([null]));
        assert!(record
            .get("dsAttrTypeStandard:AuthenticationAuthority")
            .is_none());
        let record = parse(opaque_auth.as_bytes()).unwrap();
        assert_eq!(
            record["dsAttrTypeStandard:AuthenticationAuthority"],
            json!([null])
        );
    }

    #[test]
    fn rejects_ambiguous_directory_services_records() {
        for inner in [
            "<dict><key>UniqueID</key><array/><key>UniqueID</key><array/></dict>",
            "<dict><key>UniqueID</key></dict>",
            "<dict><key>AuthenticationAuthority</key><array>unexpected</array></dict>",
            "<dict/><dict/>",
            "<array/>",
        ] {
            assert!(parse(format!("<plist>{inner}</plist>").as_bytes()).is_err());
        }
    }
}
