// synthetic probe for crates/dotnet endpoint extraction: every case below is also in
// crates/dotnet/fixtures/controllers-probe.synthetic.cs; routes.txt is what MapControllers registers.
using Microsoft.AspNetCore.Mvc;

namespace Probe;

[ApiController]
[Route("api/[Controller]")]
public class UpperTokenController : ControllerBase
{
    [HttpGet("[Action]")]
    public IActionResult ListAll() => Ok();
}

public abstract class BaseApiController : ControllerBase
{
    [HttpGet("health")]
    public IActionResult Health() => Ok();
}

[ApiController]
[Route("api/derived")]
public class DerivedController : BaseApiController
{
    [HttpGet("own")]
    public IActionResult Own() => Ok();
}

[ApiController]
[Route("api/[controller]")]
public class GenericController<T> : ControllerBase
{
    [HttpGet("x")]
    public IActionResult X() => Ok();
}

[ApiController]
[Route("api/mixed")]
public class MixedController : ControllerBase
{
    [HttpGet("a"), HttpPost("b")]
    public IActionResult Two() => Ok();

    [Route("r")]
    [HttpGet]
    [HttpPost("p")]
    public IActionResult RouteAndVerbs() => Ok();

    [HttpGet("{id:int}")]
    public IActionResult Constrained<TItem>(int id) where TItem : class => Ok();

    [HttpGet("after")]
    public IActionResult After() => Ok();

    [HttpGet("own1")]
    [Route("own2")]
    public IActionResult OwnTemplates() => Ok();

    [HttpGet]
    [HttpPost]
    [Route("both")]
    public IActionResult PlainVerbsWithRoute() => Ok();

    [AcceptVerbs("GET", "POST", Route = "av")]
    public IActionResult Accepting() => Ok();

    [AcceptVerbs("put")]
    public IActionResult AcceptingNoRoute() => Ok();

    [HttpGet("priv")]
    private IActionResult Hidden() => Ok();

    [HttpGet("prot")]
    protected IActionResult Guarded() => Ok();

    [HttpGet("stat")]
    public static IActionResult Shared() => null!;

    [HttpGet("esc[[x]]")]
    public IActionResult Escaped() => Ok();

    [HttpGet("[CONTROLLER]/[ACTION]")]
    public IActionResult ShoutTokens() => Ok();

    [NonAction]
    [HttpGet("skipped")]
    public IActionResult Skipped() => Ok();

    [ProducesResponseType(200)]
    public IActionResult OnlyFilters() => Ok();

    public MixedController() { }

    public override string ToString() => "x";
}

[ApiController]
public class NoRouteController : ControllerBase
{
    [HttpGet("noroute/[controller]/[action]")]
    public IActionResult GetThingAsync() => Ok();
}

[Route("api/[controller]/[action]")]
public class ConventionalController : Controller
{
    public IActionResult Index() => Ok();

    [HttpPost]
    public IActionResult Save() => Ok();
}

[ApiController]
[Route("api/ext")]
public class ExpressionController : ControllerBase
{
    [HttpGet("one")]
    public IActionResult One()
        => Ok();

    [HttpGet("two")]
    public ActionResult<(int A, string B)> Two() => (1, "b");

    [HttpGet("three")]
    public IActionResult Three(string s = "{x}") => Ok();
}

[ApiController]
[Route("api/hidden")]
internal class InternalController : ControllerBase
{
    [HttpGet("i")]
    public IActionResult I() => Ok();
}

[ApiController]
[Route("api/shout")]
public class ShoutCONTROLLER : ControllerBase
{
    [HttpGet("[controller]")]
    public IActionResult S() => Ok();
}

[ApiController]
[Route("api/plain")]
public class PlainBase : ControllerBase
{
    [HttpGet("p")]
    public IActionResult P() => Ok();
}

[ApiController]
[Route("api/notacontroller")]
public static class StaticHelper
{
    [HttpGet("s")]
    public static IActionResult S() => null!;
}

[ApiController]
[Route("api/disposable")]
public class DisposableController : ControllerBase, IDisposable
{
    [HttpGet("d")]
    public IActionResult D() => Ok();

    public void Dispose() { }
}

[ApiController]
[Route("api/outer")]
public class OuterController : ControllerBase
{
    [HttpGet("o")]
    public IActionResult O() => Ok();

    [ApiController]
    [Route("api/nested")]
    public class NestedController : ControllerBase
    {
        [HttpGet("n")]
        public IActionResult N() => Ok();
    }
}
