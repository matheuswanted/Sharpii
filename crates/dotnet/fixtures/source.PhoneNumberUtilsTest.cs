using FluentAssertions;
using VendorSmart.Core.Common.Utils;
using Xunit;

namespace VendorSmart.Core.Api.UnitTest.Utils;

public class PhoneNumberUtilsTest
{
    [Theory]
    [InlineData("(212) 555-0100", "12125550100")]
    [InlineData("212-555-0100", "12125550100")]
    [InlineData("2125550100", "12125550100")]
    [InlineData("+1 303.555.1234", "13035551234")]
    [InlineData("13035551234", "13035551234")]
    [InlineData("1 (303) 555-1234", "13035551234")]
    public void ToCanonical_ShouldStripFormattingAndPrependCountryCode(string raw, string expected)
    {
        PhoneNumberUtils.ToCanonical(raw).Should().Be(expected);
    }

    [Theory]
    [InlineData(null)]
    [InlineData("")]
    [InlineData("   ")]
    [InlineData("()- +.")]
    public void ToCanonical_ShouldReturnNull_ForEmptyOrFormattingOnlyInput(string raw)
    {
        PhoneNumberUtils.ToCanonical(raw).Should().BeNull();
    }

    [Theory]
    [InlineData("1212", "1212")]
    [InlineData("212", "212")]
    public void ToCanonical_ShouldNotPrependCountryCode_ForPartialInput(string raw, string expected)
    {
        PhoneNumberUtils.ToCanonical(raw).Should().Be(expected);
    }

    [Fact]
    public void ToCanonical_ShouldBeIdempotent_ForAlreadyCanonicalValue()
    {
        var once = PhoneNumberUtils.ToCanonical("(212) 555-0100");

        PhoneNumberUtils.ToCanonical(once).Should().Be(once);
    }
}
