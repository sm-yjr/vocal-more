"""Tests for GitHub/Sparkle enclosure URL normalization."""

from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path


SCRIPT = Path(__file__).parents[1] / "packaging" / "macos" / "normalize_appcast_urls.py"
SPEC = spec_from_file_location("normalize_appcast_urls", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
MODULE = module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


def test_normalizes_delta_name_and_release_tag():
    xml = (
        '<enclosure url="https://github.com/sm-yjr/vocal-more/releases/download/'
        'v0.3.18/Vocal%20More0.3.18-0.3.17.delta"/>'
    )

    normalized = MODULE.normalize_appcast_urls(xml)

    assert normalized.endswith(
        '/releases/download/v0.3.18/Vocal.More0.3.18-0.3.17.delta"/>'
    )


def test_repairs_historical_dmg_rewritten_to_current_release():
    xml = (
        '<enclosure url="https://github.com/sm-yjr/vocal-more/releases/download/'
        'v0.3.18/Vocal-More-0.3.17.dmg"/>'
    )

    normalized = MODULE.normalize_appcast_urls(xml)

    assert normalized.endswith(
        '/releases/download/v0.3.17/Vocal-More-0.3.17.dmg"/>'
    )


def test_prerelease_and_bare_tags_preserve_exact_release_urls():
    xml = ('<enclosure url="https://github.com/sm-yjr/vocal-more/releases/download/'
           'v0.4.18-alpha.2/Vocal%20More0.4.18a2-0.4.18a1.delta"/>')
    normalized = MODULE.normalize_appcast_urls(xml, tag_map={"0.4.18a2": "0.4.18-alpha.2"})
    assert normalized.endswith('/releases/download/0.4.18-alpha.2/Vocal.More0.4.18a2-0.4.18a1.delta"/>')


def test_date_build_deltas_map_current_and_preserve_historical_release_tags():
    xml = (
        '<enclosure url="https://github.com/sm-yjr/vocal-more/releases/download/'
        'v0.9.7/Vocal.More26.1211.21-20.delta"/>'
        '<enclosure url="https://github.com/sm-yjr/vocal-more/releases/download/'
        'v0.9.8/Vocal%20More26.1212.22-26.1211.21.delta"/>'
    )
    normalized = MODULE.normalize_appcast_urls(xml, tag_map={"26.1212.22": "v0.9.8"})
    assert '/releases/download/v0.9.7/Vocal.More26.1211.21-20.delta"/>' in normalized
    assert '/releases/download/v0.9.8/Vocal.More26.1212.22-26.1211.21.delta"/>' in normalized
